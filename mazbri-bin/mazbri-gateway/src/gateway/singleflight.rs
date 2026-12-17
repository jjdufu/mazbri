//! Two-tier bounded singleflight coalescing for `CBPro` `cost_saving` snapshot fills:
//! 1. In-process `DashMap + watch` coalescing: collapses concurrent identical requests within one
//!    gateway replica; Leader broadcasts `Hit` (non-PDF `2xx` eligible) or `Passthrough` on
//!    error / non-2xx / rule miss / Drop cancellation.
//! 2. Cross-replica Redis lease (`SET NX EX <1..=10>s`): skips cross-replica wait when
//!    `pdf_cache_url_jsonpath` is configured; `Drop` releases via exact-token Lua `DEL`.

use dashmap::DashMap;
use mazbri_billing::ServedBy;
use mazbri_core::redis::{RedisClient, RedisScript};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, LazyLock};
use std::time::Duration;
use tokio::sync::watch;
use tracing::debug;
use uuid::Uuid;

pub(crate) const CROSS_REPLICA_POLL_INTERVAL: Duration = Duration::from_millis(50);
pub(crate) const CROSS_REPLICA_MAX_WAIT: Duration = Duration::from_millis(1_500);

static RELEASE_LEASE_LUA: LazyLock<RedisScript> = LazyLock::new(|| {
    RedisScript::new(
        "if redis.call('GET', KEYS[1]) == ARGV[1] then return redis.call('DEL', KEYS[1]) else return 0 end",
    )
});

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub(crate) struct SingleflightKey {
    pub(crate) scope_key: String,
    pub(crate) product_id: String,
    pub(crate) biz_fingerprint: String,
}

#[derive(Debug, Clone)]
pub(crate) struct NormalizedSnapshot {
    pub(crate) status: u16,
    pub(crate) content_type: String,
    pub(crate) body_bytes: Vec<u8>,
    pub(crate) served_by: ServedBy,
}

#[derive(Debug, Clone)]
pub(crate) enum SingleflightOutcome {
    Hit(Arc<NormalizedSnapshot>),
    Passthrough,
}

struct InProcessSlot {
    slot_id: u64,
    tx: watch::Sender<Option<SingleflightOutcome>>,
}

pub(crate) enum InProcessAcquire {
    Leader(InProcessLeaderGuard),
    Follower(watch::Receiver<Option<SingleflightOutcome>>),
}

pub(crate) struct InProcessLeaderGuard {
    slots: Arc<DashMap<SingleflightKey, InProcessSlot>>,
    key: SingleflightKey,
    slot_id: u64,
    tx: watch::Sender<Option<SingleflightOutcome>>,
    settled: bool,
}

impl InProcessLeaderGuard {
    fn remove_slot(&self) {
        self.slots
            .remove_if(&self.key, |_, slot| slot.slot_id == self.slot_id);
    }

    pub(crate) fn complete_hit(mut self, snapshot: Arc<NormalizedSnapshot>) {
        self.settled = true;
        self.remove_slot();
        let _ = self.tx.send(Some(SingleflightOutcome::Hit(snapshot)));
    }

    pub(crate) fn complete_passthrough(mut self) {
        self.settled = true;
        self.remove_slot();
        let _ = self.tx.send(Some(SingleflightOutcome::Passthrough));
    }
}

impl Drop for InProcessLeaderGuard {
    fn drop(&mut self) {
        if self.settled {
            return;
        }
        self.settled = true;
        self.remove_slot();
        let _ = self.tx.send(Some(SingleflightOutcome::Passthrough));
    }
}

pub(crate) struct SingleflightLeaseGuard {
    redis: RedisClient,
    key: String,
    token: String,
    released: bool,
}

impl SingleflightLeaseGuard {
    pub(crate) async fn release_now(&mut self) {
        if self.released {
            return;
        }
        self.released = true;
        if let Err(err) = self
            .redis
            .invoke_script_i64(
                &RELEASE_LEASE_LUA,
                std::slice::from_ref(&self.key),
                std::slice::from_ref(&self.token),
            )
            .await
        {
            debug!(
                sf_key = %self.key,
                error = %err,
                "Failed to release CBPro cross-replica singleflight lease"
            );
        }
    }
}

impl Drop for SingleflightLeaseGuard {
    fn drop(&mut self) {
        if self.released {
            return;
        }
        self.released = true;
        let Ok(handle) = tokio::runtime::Handle::try_current() else {
            return;
        };
        let redis = self.redis.clone();
        let key = self.key.clone();
        let token = self.token.clone();
        handle.spawn(async move {
            let _ = redis
                .invoke_script_i64(
                    &RELEASE_LEASE_LUA,
                    std::slice::from_ref(&key),
                    std::slice::from_ref(&token),
                )
                .await;
        });
    }
}

pub(crate) enum CrossReplicaLease {
    Leader(SingleflightLeaseGuard),
    Follower { key: String },
    FailOpen,
}

#[derive(Clone)]
pub struct SingleflightCoordinator {
    slots: Arc<DashMap<SingleflightKey, InProcessSlot>>,
    next_slot_id: Arc<AtomicU64>,
    redis: RedisClient,
}

impl SingleflightCoordinator {
    #[must_use]
    pub fn new(redis: RedisClient) -> Self {
        Self {
            slots: Arc::new(DashMap::new()),
            next_slot_id: Arc::new(AtomicU64::new(1)),
            redis,
        }
    }

    pub(crate) fn acquire_in_process(&self, key: SingleflightKey) -> InProcessAcquire {
        use dashmap::mapref::entry::Entry;
        match self.slots.entry(key.clone()) {
            Entry::Occupied(entry) => InProcessAcquire::Follower(entry.get().tx.subscribe()),
            Entry::Vacant(entry) => {
                let (tx, _rx) = watch::channel(None);
                let slot_id = self.next_slot_id.fetch_add(1, Ordering::Relaxed);
                entry.insert(InProcessSlot {
                    slot_id,
                    tx: tx.clone(),
                });
                InProcessAcquire::Leader(InProcessLeaderGuard {
                    slots: Arc::clone(&self.slots),
                    key,
                    slot_id,
                    tx,
                    settled: false,
                })
            }
        }
    }

    pub(crate) async fn wait_in_process(
        mut rx: watch::Receiver<Option<SingleflightOutcome>>,
        max_wait: Duration,
    ) -> Option<Arc<NormalizedSnapshot>> {
        let Ok(Ok(guard)) = tokio::time::timeout(max_wait, rx.wait_for(Option::is_some)).await
        else {
            return None;
        };
        match &*guard {
            Some(SingleflightOutcome::Hit(snapshot)) => Some(Arc::clone(snapshot)),
            Some(SingleflightOutcome::Passthrough) | None => None,
        }
    }

    #[must_use]
    pub fn compute_lease_ttl_secs(product_timeout_secs: i32) -> usize {
        usize::try_from(product_timeout_secs.clamp(1, 10)).unwrap_or(1)
    }

    pub(crate) async fn try_acquire_cross_replica_lease(
        &self,
        scope_key: &str,
        product_id: &str,
        biz_fingerprint: &str,
        product_timeout_secs: i32,
    ) -> CrossReplicaLease {
        let lease_ttl_secs = Self::compute_lease_ttl_secs(product_timeout_secs);
        let sf_key = self
            .redis
            .cbpro_singleflight_key(scope_key, product_id, biz_fingerprint);
        let token = Uuid::now_v7().to_string();
        match self
            .redis
            .set_nx_ex(&sf_key, token.as_bytes(), lease_ttl_secs)
            .await
        {
            Ok(true) => CrossReplicaLease::Leader(SingleflightLeaseGuard {
                redis: self.redis.clone(),
                key: sf_key,
                token,
                released: false,
            }),
            Ok(false) => CrossReplicaLease::Follower { key: sf_key },
            Err(err) => {
                debug!(
                    sf_key = %sf_key,
                    error = %err,
                    "CBPro singleflight Redis lease failed; failing open to live upstream"
                );
                CrossReplicaLease::FailOpen
            }
        }
    }

    pub(crate) async fn lease_exists(&self, key: &str) -> bool {
        self.redis.exists(key).await.unwrap_or(true)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    #[test]
    fn lease_ttl_secs_is_clamped_between_1_and_10_seconds() {
        assert_eq!(SingleflightCoordinator::compute_lease_ttl_secs(-5), 1);
        assert_eq!(SingleflightCoordinator::compute_lease_ttl_secs(0), 1);
        assert_eq!(SingleflightCoordinator::compute_lease_ttl_secs(1), 1);
        assert_eq!(SingleflightCoordinator::compute_lease_ttl_secs(7), 7);
        assert_eq!(SingleflightCoordinator::compute_lease_ttl_secs(10), 10);
        assert_eq!(SingleflightCoordinator::compute_lease_ttl_secs(30), 10);
    }

    #[tokio::test]
    async fn in_process_coalescing_delivers_hit_and_cleans_up_on_leader_drop() {
        let redis = RedisClient::unconnected("redis://127.0.0.1:1").unwrap();
        let coord = SingleflightCoordinator::new(redis);
        let key = SingleflightKey {
            scope_key: "__shared__".into(),
            product_id: "8000000001".into(),
            biz_fingerprint: "fp-1".into(),
        };

        // Case 1: Leader drops (cancelled) -> slot removed and follower wakes with None (passthrough).
        let leader = match coord.acquire_in_process(key.clone()) {
            InProcessAcquire::Leader(g) => g,
            InProcessAcquire::Follower(_) => panic!("expected leader"),
        };
        let follower_rx = match coord.acquire_in_process(key.clone()) {
            InProcessAcquire::Follower(rx) => rx,
            InProcessAcquire::Leader(_) => panic!("expected follower"),
        };
        drop(leader);
        let outcome =
            SingleflightCoordinator::wait_in_process(follower_rx, Duration::from_millis(500)).await;
        assert!(outcome.is_none());
        assert!(coord.slots.is_empty());

        // Case 2: New leader hits -> follower receives Arc<NormalizedSnapshot>.
        let leader2 = match coord.acquire_in_process(key.clone()) {
            InProcessAcquire::Leader(g) => g,
            InProcessAcquire::Follower(_) => panic!("expected leader2"),
        };
        let follower_rx2 = match coord.acquire_in_process(key.clone()) {
            InProcessAcquire::Follower(rx) => rx,
            InProcessAcquire::Leader(_) => panic!("expected follower2"),
        };
        let snap = Arc::new(NormalizedSnapshot {
            status: 200,
            content_type: "application/json".into(),
            body_bytes: br#"{"code":0}"#.to_vec(),
            served_by: ServedBy::CbproInline,
        });
        leader2.complete_hit(Arc::clone(&snap));
        let received =
            SingleflightCoordinator::wait_in_process(follower_rx2, Duration::from_millis(500))
                .await
                .expect("follower must receive hit");
        assert_eq!(received.body_bytes, br#"{"code":0}"#);
        assert_eq!(received.served_by, ServedBy::CbproInline);
        assert!(coord.slots.is_empty());
    }

    async fn read_resp_command<R>(reader: &mut R) -> Option<Vec<String>>
    where
        R: tokio::io::AsyncBufRead + Unpin,
    {
        use tokio::io::AsyncBufReadExt;

        let mut line = String::new();
        if reader.read_line(&mut line).await.ok()? == 0 {
            return None;
        }
        let count: usize = line.trim_end().strip_prefix('*')?.parse().ok()?;
        let mut items = Vec::with_capacity(count);
        for _ in 0..count {
            line.clear();
            reader.read_line(&mut line).await.ok()?;
            let len: usize = line.trim_end().strip_prefix('$')?.parse().ok()?;
            let mut buf = vec![0u8; len + 2];
            reader.read_exact(&mut buf).await.ok()?;
            items.push(String::from_utf8_lossy(&buf[..len]).into_owned());
        }
        Some(items)
    }

    #[tokio::test]
    async fn cross_replica_lease_uses_seconds_ttl_and_drop_executes_exact_token_lua() {
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
        let addr = listener.local_addr().expect("addr");
        let cmds: Arc<Mutex<Vec<Vec<String>>>> = Arc::new(Mutex::new(Vec::new()));
        let cmds_srv = Arc::clone(&cmds);
        let (done_tx, mut done_rx) = tokio::sync::mpsc::channel::<()>(4);

        tokio::spawn(async move {
            while let Ok((sock, _)) = listener.accept().await {
                let cmds_conn = Arc::clone(&cmds_srv);
                let done = done_tx.clone();
                tokio::spawn(async move {
                    let (rd, mut wr) = sock.into_split();
                    let mut reader = tokio::io::BufReader::new(rd);
                    while let Some(args) = read_resp_command(&mut reader).await {
                        let cmd = args.first().map_or("", String::as_str);
                        let reply: &[u8] = if cmd.eq_ignore_ascii_case("HELLO") {
                            b"-NOPROTO unsupported protocol version\r\n"
                        } else if cmd.eq_ignore_ascii_case("PING") {
                            b"+PONG\r\n"
                        } else if cmd.eq_ignore_ascii_case("SET") {
                            cmds_conn.lock().unwrap().push(args);
                            b"+OK\r\n"
                        } else if cmd.eq_ignore_ascii_case("EVALSHA") {
                            cmds_conn.lock().unwrap().push(args);
                            b"-NOSCRIPT No matching script. Please use EVAL.\r\n"
                        } else if cmd.eq_ignore_ascii_case("EVAL")
                            || cmd.eq_ignore_ascii_case("SCRIPT")
                        {
                            cmds_conn.lock().unwrap().push(args);
                            let _ = done.try_send(());
                            b":1\r\n"
                        } else {
                            b"+OK\r\n"
                        };
                        if wr.write_all(reply).await.is_err() {
                            break;
                        }
                    }
                });
            }
        });

        let redis = RedisClient::connect(&format!("redis://{addr}"))
            .await
            .expect("connect mock redis");
        let coord = SingleflightCoordinator::new(redis);
        let lease = coord
            .try_acquire_cross_replica_lease("t1", "8000000001", "fp-xyz", 30)
            .await;
        let CrossReplicaLease::Leader(guard) = lease else {
            panic!("expected leader lease");
        };
        let sf_key = guard.key.clone();
        let token = guard.token.clone();
        // Drop triggers exact-token Lua DEL via tokio::spawn.
        drop(guard);

        let _ = tokio::time::timeout(Duration::from_secs(2), done_rx.recv()).await;
        tokio::time::sleep(Duration::from_millis(50)).await;

        let captured = cmds.lock().unwrap().clone();
        let set_cmd = captured
            .iter()
            .find(|args| args.first().is_some_and(|c| c.eq_ignore_ascii_case("SET")))
            .expect("SET command recorded");
        assert!(set_cmd.contains(&sf_key), "{set_cmd:?}");
        assert!(set_cmd.contains(&"NX".to_string()), "{set_cmd:?}");
        assert!(
            set_cmd.windows(2).any(|w| w == ["EX", "10"]),
            "SET must use seconds-level EX 10 (never 30000 ms): {set_cmd:?}"
        );
        let eval_cmd = captured
            .iter()
            .find(|args| {
                args.first().is_some_and(|c| {
                    c.eq_ignore_ascii_case("EVAL") || c.eq_ignore_ascii_case("EVALSHA")
                })
            })
            .expect("EVAL/EVALSHA command recorded");
        assert!(
            eval_cmd.contains(&token),
            "Lua release must pass exact lease token: {eval_cmd:?}"
        );
    }
}
