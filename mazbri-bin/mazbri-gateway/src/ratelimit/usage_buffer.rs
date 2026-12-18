use super::metrics::LOCAL_RATELIMIT_USAGE_BUFFER_DROPPED_TOTAL;
use mazbri_rpc::ratelimit::UsageDelta;
use parking_lot::Mutex;
use std::collections::VecDeque;
use std::mem;
use std::sync::Arc;

#[derive(Debug, Clone)]
pub struct UsageDeltaRecord {
    pub delta: UsageDelta,
}

#[derive(Clone)]
pub struct UsageDeltaBuffer {
    inner: Arc<Mutex<VecDeque<UsageDeltaRecord>>>,
    max_entries: usize,
}

impl UsageDeltaBuffer {
    pub fn new(max_entries: usize) -> Self {
        Self {
            inner: Arc::new(Mutex::new(VecDeque::with_capacity(max_entries.min(1024)))),
            max_entries: max_entries.max(1),
        }
    }

    fn push_locked(guard: &mut VecDeque<UsageDeltaRecord>, max_entries: usize, delta: UsageDelta) {
        if guard.len() >= max_entries {
            let critical = delta.denied_count > 0 || delta.degraded;
            if critical {
                // Drop oldest in O(1) to retain the denial signal for control-plane ingest.
                if guard.pop_front().is_some() {
                    LOCAL_RATELIMIT_USAGE_BUFFER_DROPPED_TOTAL
                        .with_label_values(&["evict_oldest"])
                        .inc();
                }
            } else {
                LOCAL_RATELIMIT_USAGE_BUFFER_DROPPED_TOTAL
                    .with_label_values(&["reject_new"])
                    .inc();
                return;
            }
        }
        guard.push_back(UsageDeltaRecord { delta });
    }

    /// Record a usage delta. When the buffer is full:
    /// - non-critical allow deltas are dropped (metric++);
    /// - deny/degraded deltas drop the oldest entry to make room (metric++).
    ///
    /// Either path never affects the already-made HTTP decision.
    pub fn record(&self, delta: UsageDelta) {
        let mut guard = self.inner.lock();
        Self::push_locked(&mut guard, self.max_entries, delta);
    }

    /// Batch re-queue deltas after a failed flush under a single lock acquisition in O(N).
    pub fn requeue_batch(&self, deltas: Vec<UsageDelta>) {
        if deltas.is_empty() {
            return;
        }
        let mut guard = self.inner.lock();
        for delta in deltas {
            Self::push_locked(&mut guard, self.max_entries, delta);
        }
    }

    pub fn drain(&self) -> Vec<UsageDeltaRecord> {
        let mut guard = self.inner.lock();
        mem::take(&mut *guard).into_iter().collect()
    }
}
