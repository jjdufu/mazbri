//! 请求级重试台账：一次客户请求内每一次重发（渠道切换、配置未命中重发、传输重试、
//! bypass 内部换票 / 换连接）各记一个原因，访问日志 `retry_count` / `retry_reasons` 都从这里取。
//!
//! 对标 Envoy `%UPSTREAM_REQUEST_ATTEMPT_COUNT%`、Kong `tries[]`：一次请求一行访问日志，
//! 重试明细挂在同一行上。台账是 tokio task-local，由 [`scope_retry_ledger`] 在拒绝日志层
//! （包住鉴权、限流与处理函数）建立，成功和失败两条访问日志路径读到的是同一份。

use std::future::Future;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

tokio::task_local! {
    static RETRY_LEDGER: RetryLedger;
}

#[derive(Debug, Default)]
struct RetryLedgerInner {
    reasons: Mutex<Vec<String>>,
    /// 本次请求累计的上游纯网络等待时间（微秒），覆盖所有渠道尝试、重试与超时。
    upstream_wire_us: AtomicU64,
}

#[derive(Debug, Clone, Default)]
pub struct RetryLedger(Arc<RetryLedgerInner>);

impl RetryLedger {
    fn push(&self, reason: String) {
        self.0
            .reasons
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(reason);
    }

    fn add_upstream_wire_us(&self, us: u64) {
        if us > 0 {
            let _ =
                self.0
                    .upstream_wire_us
                    .try_update(Ordering::Relaxed, Ordering::Relaxed, |cur| {
                        Some(cur.saturating_add(us))
                    });
        }
    }

    /// 已记下的重试原因（按发生顺序）。
    #[must_use]
    pub fn reasons(&self) -> Vec<String> {
        self.0
            .reasons
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    /// 已累计的上游网络耗时（微秒）。
    #[must_use]
    pub fn upstream_wire_us(&self) -> u64 {
        self.0.upstream_wire_us.load(Ordering::Relaxed)
    }
}

/// 在新台账作用域内运行 `future`，返回结果与台账。
pub async fn scope_retry_ledger<F: Future>(future: F) -> (F::Output, RetryLedger) {
    let ledger = RetryLedger::default();
    let output = RETRY_LEDGER.scope(ledger.clone(), future).await;
    (output, ledger)
}

/// 记一次重发；不在请求作用域内（如单测、后台任务）时忽略。
pub fn note_retry(reason: &str) {
    let _ = RETRY_LEDGER.try_with(|ledger| ledger.push(reason.to_string()));
}

/// 累加本次尝试的上游纯网络耗时；不在请求作用域内时忽略。
pub fn note_upstream_wire(duration: Duration) {
    let us = mazbri_core::num::micros_u64(duration);
    if us > 0 {
        let _ = RETRY_LEDGER.try_with(|ledger| ledger.add_upstream_wire_us(us));
    }
}

/// 当前请求已累计的上游网络耗时（微秒）；不在作用域内时为 0。
#[must_use]
pub fn current_upstream_wire_us() -> u64 {
    RETRY_LEDGER
        .try_with(RetryLedger::upstream_wire_us)
        .unwrap_or(0)
}

/// 记 bypass 透传的内部重试：每个原因一项；原因少于次数时用 `upstream_internal` 补齐。
pub fn note_internal_retries(count: u32, reasons: &[String]) {
    let _ = RETRY_LEDGER.try_with(|ledger| {
        for reason in reasons {
            ledger.push(reason.clone());
        }
        let missing = (count as usize).saturating_sub(reasons.len());
        for _ in 0..missing {
            ledger.push("upstream_internal".to_string());
        }
    });
}

/// 当前请求已记下的重试原因；不在作用域内时为空。
#[must_use]
pub fn current_retry_reasons() -> Vec<String> {
    RETRY_LEDGER
        .try_with(RetryLedger::reasons)
        .unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn ledger_collects_reasons_in_order() {
        let ((), ledger) = scope_retry_ledger(async {
            note_retry("config_cache_miss");
            note_internal_retries(2, &["auth_rejected:http_status".to_string()]);
            note_retry("channel_switch");
            assert_eq!(current_retry_reasons().len(), 4);
        })
        .await;
        assert_eq!(
            ledger.reasons(),
            vec![
                "config_cache_miss",
                "auth_rejected:http_status",
                "upstream_internal",
                "channel_switch"
            ]
        );
    }

    #[tokio::test]
    async fn ledger_accumulates_upstream_wire_us_across_attempts() {
        let ((), ledger) = scope_retry_ledger(async {
            note_upstream_wire(Duration::from_micros(1_250));
            note_upstream_wire(Duration::from_micros(3_400));
            note_upstream_wire(Duration::ZERO);
            assert_eq!(current_upstream_wire_us(), 4_650);
        })
        .await;
        assert_eq!(ledger.upstream_wire_us(), 4_650);
    }

    #[test]
    fn outside_scope_is_a_no_op() {
        note_retry("transport");
        note_upstream_wire(Duration::from_millis(5));
        assert_eq!(current_retry_reasons(), Vec::<String>::new());
        assert_eq!(current_upstream_wire_us(), 0);
    }
}
