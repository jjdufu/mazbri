use crate::config::UpstreamWarmupConfig;
use futures::StreamExt as _;
use mazbri_service::CancellationToken;
use mazbri_upstream_runtime::{RuntimeEngine, WarmTargetSpec};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::time::{Duration, Instant};

const WARMUP_TARGET_CONCURRENCY: usize = 2;

struct CycleStats {
    targets_ok: usize,
    targets_failed: usize,
    pooled_connections: usize,
}

pub fn spawn_upstream_warmup(
    engine: RuntimeEngine,
    cfg: UpstreamWarmupConfig,
    shutdown: CancellationToken,
) -> Option<tokio::task::JoinHandle<()>> {
    if !cfg.enabled || cfg.targets.is_empty() {
        return None;
    }
    tracing::info!(
        targets = cfg.targets.len(),
        interval_secs = cfg.interval_secs,
        connections_per_target = cfg.connections_per_target,
        probe_timeout_ms = cfg.probe_timeout_ms,
        "Spawned upstream HTTP connection pool keepalive warmup worker"
    );
    let interval_dur = Duration::from_secs(cfg.interval_secs.max(1));
    let probe_timeout = Duration::from_millis(cfg.probe_timeout_ms.max(1));
    let first_cycle = AtomicBool::new(true);

    Some(tokio::spawn(async move {
        let mut ticker = tokio::time::interval(interval_dur);
        ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        loop {
            tokio::select! {
                biased;
                () = shutdown.cancelled() => break,
                _ = ticker.tick() => {}
            }
            let cycle_started = Instant::now();
            let stats = run_warmup_cycle(&engine, &cfg, probe_timeout, &shutdown).await;
            if shutdown.is_cancelled() {
                break;
            }
            if first_cycle.swap(false, Ordering::Relaxed) {
                tracing::info!(
                    targets_ok = stats.targets_ok,
                    targets_failed = stats.targets_failed,
                    pooled_connections = stats.pooled_connections,
                    elapsed_ms = cycle_started.elapsed().as_millis(),
                    "Initial upstream HTTP connection pool warmup completed"
                );
            } else {
                tracing::debug!(
                    targets_ok = stats.targets_ok,
                    targets_failed = stats.targets_failed,
                    pooled_connections = stats.pooled_connections,
                    elapsed_ms = cycle_started.elapsed().as_millis(),
                    "Periodic upstream HTTP connection pool warmup completed"
                );
            }
        }
    }))
}

async fn run_warmup_cycle(
    engine: &RuntimeEngine,
    cfg: &UpstreamWarmupConfig,
    probe_timeout: Duration,
    shutdown: &CancellationToken,
) -> CycleStats {
    let targets_ok = AtomicUsize::new(0);
    let targets_failed = AtomicUsize::new(0);
    let pooled_connections = AtomicUsize::new(0);

    futures::stream::iter(&cfg.targets)
        .for_each_concurrent(WARMUP_TARGET_CONCURRENCY, |target| {
            let ok_ref = &targets_ok;
            let fail_ref = &targets_failed;
            let pooled_ref = &pooled_connections;
            async move {
                if shutdown.is_cancelled() {
                    return;
                }
                let spec = WarmTargetSpec {
                    url: target.url.trim(),
                    method: target.method.trim(),
                    connections: target.connections.unwrap_or(cfg.connections_per_target),
                    h2c: target.h2c,
                    tls: target.tls.as_ref(),
                    probe_timeout,
                };
                let fut = engine.warm_http_target(spec);
                tokio::select! {
                    biased;
                    () = shutdown.cancelled() => {}
                    res = fut => match res {
                        Ok(n) => {
                            ok_ref.fetch_add(1, Ordering::Relaxed);
                            pooled_ref.fetch_add(n, Ordering::Relaxed);
                        }
                        Err(e) => {
                            fail_ref.fetch_add(1, Ordering::Relaxed);
                            tracing::debug!(
                                url = %target.url,
                                error = %e,
                                "Upstream HTTP pool warmup probe failed"
                            );
                        }
                    },
                }
            }
        })
        .await;

    CycleStats {
        targets_ok: targets_ok.load(Ordering::Relaxed),
        targets_failed: targets_failed.load(Ordering::Relaxed),
        pooled_connections: pooled_connections.load(Ordering::Relaxed),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::UpstreamWarmupTarget;
    use mazbri_upstream_runtime::{HttpClientDefaults, SsrfChecker};
    use std::sync::Arc;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    #[tokio::test]
    async fn periodic_warmup_keeps_pool_alive_beyond_idle_timeout() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let accepted = Arc::new(AtomicUsize::new(0));
        let accepted_srv = Arc::clone(&accepted);

        let srv = tokio::spawn(async move {
            while let Ok((mut stream, _)) = listener.accept().await {
                accepted_srv.fetch_add(1, Ordering::Relaxed);
                tokio::spawn(async move {
                    let mut buf = [0u8; 1024];
                    while let Ok(n) = stream.read(&mut buf).await {
                        if n == 0 {
                            break;
                        }
                        if stream
                            .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\nok")
                            .await
                            .is_err()
                        {
                            break;
                        }
                    }
                });
            }
        });

        let ssrf = SsrfChecker::with_allow_private_and_loopback(true, true);
        let defaults =
            HttpClientDefaults::new("reqwest", Duration::from_secs(1), Duration::from_secs(1))
                .with_pool_max_idle_per_host(16)
                .with_pool_idle_timeout(Duration::from_millis(1600));
        let client = Arc::new(defaults.build_client(&ssrf).unwrap());
        let engine =
            RuntimeEngine::new(Arc::clone(&client), ssrf).with_http_client_defaults(defaults);

        let url = format!("http://{addr}/health");
        let cfg = UpstreamWarmupConfig {
            enabled: true,
            interval_secs: 1,
            probe_timeout_ms: 500,
            connections_per_target: 4,
            targets: vec![UpstreamWarmupTarget {
                url: url.clone(),
                method: "GET".to_string(),
                connections: Some(4),
                h2c: false,
                tls: None,
            }],
        };
        let shutdown = CancellationToken::new();
        let handle = spawn_upstream_warmup(engine, cfg, shutdown.clone()).expect("spawned");

        // Wait > 1.6s idle timeout across periodic 1s warmup refreshes.
        tokio::time::sleep(Duration::from_millis(2300)).await;
        assert_eq!(accepted.load(Ordering::Relaxed), 4);

        shutdown.cancel();
        handle.await.unwrap();
        srv.abort();
    }
}
