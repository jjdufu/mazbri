use anyhow::Result;
use std::fs::{self, File, OpenOptions};
use std::io::{self, BufWriter, Write as _};
use std::path::{Path, PathBuf};
use std::sync::OnceLock;
use std::sync::mpsc::{Receiver, SyncSender, TryRecvError, TrySendError, sync_channel};
use std::time::{Duration, SystemTime};
use tokio::spawn;
use tokio::sync::oneshot;
use tokio::time::interval;
use tracing::Level;
use tracing_appender::non_blocking::WorkerGuard;
use tracing_subscriber::filter::{FilterExt, filter_fn};
use tracing_subscriber::fmt;
use tracing_subscriber::layer::SubscriberExt;
use tracing_subscriber::util::SubscriberInitExt;
use tracing_subscriber::{EnvFilter, Layer, Registry};

/// OTLP layer with business-only span filter (drops h2/hyper transport noise).
///
/// Events are dropped except those emitted on [`crate::trace_spans::SPAN_EVENT_TARGET`],
/// which become events of the current span (circuit breaker rejection, fallback …).
/// The dependency span layer sits on top so it can enrich spans this layer created.
///
/// Generic over `S` so it can sit on top of other layers (not only bare `Registry`).
fn build_filtered_otel_layer<S>(
    tracer: opentelemetry_sdk::trace::Tracer,
    otel_debug_attrs: bool,
) -> impl Layer<S> + Send + Sync
where
    S: tracing::Subscriber
        + for<'span> tracing_subscriber::registry::LookupSpan<'span>
        + Send
        + Sync,
{
    crate::trace_spans::install_tracer(tracer.clone());
    tracing_opentelemetry::layer()
        .with_tracked_inactivity(otel_debug_attrs)
        .with_threads(otel_debug_attrs)
        .with_location(otel_debug_attrs)
        .with_tracer(tracer)
        .with_filter(filter_fn(|metadata| {
            if metadata.is_span() {
                crate::otlp::should_export_otlp_span(metadata)
            } else {
                metadata.target() == crate::trace_spans::SPAN_EVENT_TARGET
            }
        }))
        .and_then(
            crate::trace_spans::DependencySpanLayer.with_filter(filter_fn(
                crate::trace_spans::DependencySpanLayer::interested,
            )),
        )
}

/// JSON event format that appends the current OpenTelemetry `trace_id` / `span_id`
/// as top-level keys, so every service's log line can be joined to its trace.
struct OtelIdsJson(fmt::format::Format<fmt::format::Json>);

impl<S, N> fmt::FormatEvent<S, N> for OtelIdsJson
where
    S: tracing::Subscriber + for<'a> tracing_subscriber::registry::LookupSpan<'a>,
    N: for<'w> fmt::FormatFields<'w> + 'static,
{
    fn format_event(
        &self,
        ctx: &fmt::FmtContext<'_, S, N>,
        mut writer: fmt::format::Writer<'_>,
        event: &tracing::Event<'_>,
    ) -> std::fmt::Result {
        const INIT_CAP: usize = 2048;
        const MAX_KEEP_CAP: usize = 16 * 1024;
        thread_local! {
            static LOG_LINE_BUF: std::cell::RefCell<Option<String>> =
                std::cell::RefCell::new(Some(String::with_capacity(INIT_CAP)));
        }
        let ids = ctx
            .event_scope()
            .and_then(|scope| crate::trace_spans::otel_ids_of(scope))
            // Spans this layer's filter disables (e.g. `tarpc=warn` hides the
            // tarpc server span) are absent from `event_scope`; fall back to the
            // registry's current span so RPC handler logs still carry the ids.
            .or_else(|| {
                crate::trace_propagation::current_span_context()
                    .map(|span_context| (span_context.trace_id(), span_context.span_id()))
            });
        let Some((trace_id, span_id)) = ids else {
            return self.0.format_event(ctx, writer, event);
        };
        let mut line = LOG_LINE_BUF
            .with(|slot| slot.borrow_mut().take())
            .unwrap_or_else(|| String::with_capacity(INIT_CAP));
        line.clear();
        let format_res = self
            .0
            .format_event(ctx, fmt::format::Writer::new(&mut line), event);
        let write_res = if format_res.is_ok() {
            match line.rfind('}') {
                Some(end) => writer
                    .write_str(&line[..end])
                    .and_then(|()| {
                        write!(
                            writer,
                            ",\"trace_id\":\"{trace_id}\",\"span_id\":\"{span_id}\""
                        )
                    })
                    .and_then(|()| writer.write_str(&line[end..])),
                None => writer.write_str(&line),
            }
        } else {
            format_res
        };
        line.clear();
        if line.capacity() > MAX_KEEP_CAP {
            line.shrink_to(INIT_CAP);
        }
        LOG_LINE_BUF.with(|slot| {
            let mut slot = slot.borrow_mut();
            if slot.is_none() {
                *slot = Some(line);
            }
        });
        write_res
    }
}

/// One JSON log layer; `with_location` adds file/line (debug layers).
fn json_layer<S, W>(
    writer: W,
    with_location: bool,
) -> fmt::Layer<S, fmt::format::JsonFields, OtelIdsJson, W>
where
    S: tracing::Subscriber + for<'a> tracing_subscriber::registry::LookupSpan<'a>,
    W: for<'w> fmt::MakeWriter<'w> + 'static,
{
    fmt::layer()
        .fmt_fields(fmt::format::JsonFields::new())
        .event_format(OtelIdsJson(
            fmt::format()
                .json()
                .with_target(true)
                .with_file(with_location)
                .with_line_number(with_location)
                .with_current_span(true)
                .with_span_list(true),
        ))
        .with_writer(writer)
        .with_ansi(false)
}
struct RawAccessJsonVisitor<'a, 'b> {
    writer: &'a mut fmt::format::Writer<'b>,
    meta: &'a tracing::Metadata<'a>,
    wrote: bool,
    err: Option<std::fmt::Error>,
}

impl tracing::field::Visit for RawAccessJsonVisitor<'_, '_> {
    fn record_str(&mut self, field: &tracing::field::Field, value: &str) {
        if !self.wrote && field.name() == crate::logging::access::RAW_ACCESS_JSON_FIELD {
            self.wrote = true;
            let ts = chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Micros, true);
            let level = self.meta.level().as_str();
            let target = self.meta.target();
            self.err = writeln!(
                self.writer,
                "{{\"timestamp\":\"{ts}\",\"level\":\"{level}\",\"target\":\"{target}\",\"fields\":{value}}}"
            )
            .err();
        }
    }

    fn record_debug(&mut self, _field: &tracing::field::Field, _value: &dyn std::fmt::Debug) {}
}

struct TargetRouteJsonFormat(fmt::format::Format<fmt::format::Json>);

impl<S, N> fmt::FormatEvent<S, N> for TargetRouteJsonFormat
where
    S: tracing::Subscriber + for<'a> tracing_subscriber::registry::LookupSpan<'a>,
    N: for<'w> fmt::FormatFields<'w> + 'static,
{
    fn format_event(
        &self,
        ctx: &fmt::FmtContext<'_, S, N>,
        mut writer: fmt::format::Writer<'_>,
        event: &tracing::Event<'_>,
    ) -> std::fmt::Result {
        let mut visitor = RawAccessJsonVisitor {
            writer: &mut writer,
            meta: event.metadata(),
            wrote: false,
            err: None,
        };
        event.record(&mut visitor);
        if visitor.wrote {
            return visitor.err.map_or(Ok(()), Err);
        }
        self.0.format_event(ctx, writer, event)
    }
}

/// Lightweight JSON log layer for dedicated target routes (e.g. `*.access`):
/// skips active span stack traversal, `OtelIdsJson` post-processing, and `JsonFields`
/// string double-escaping by splicing pre-serialized compact `AccessLogEvent` JSON
/// directly under `"fields":{...}` (single-pass Vector VRL `parse_json!`).
fn json_target_route_layer<S, W>(
    writer: W,
    with_location: bool,
) -> fmt::Layer<S, fmt::format::JsonFields, TargetRouteJsonFormat, W>
where
    S: tracing::Subscriber + for<'a> tracing_subscriber::registry::LookupSpan<'a>,
    W: for<'w> fmt::MakeWriter<'w> + 'static,
{
    fmt::layer()
        .fmt_fields(fmt::format::JsonFields::new())
        .event_format(TargetRouteJsonFormat(
            fmt::format()
                .json()
                .with_target(true)
                .with_file(with_location)
                .with_line_number(with_location)
                .with_current_span(false)
                .with_span_list(false),
        ))
        .with_writer(writer)
        .with_ansi(false)
}
static SERVICE_NAME: OnceLock<String> = OnceLock::new();
const LOG_INSTANCE_ENV: &str = "MAZBRI_LOG_INSTANCE_ID";
const POD_NAME_ENV: &str = "POD_NAME";
const HOSTNAME_ENV: &str = "HOSTNAME";
const DIRECT_ACCESS_CHANNEL_CAPACITY: usize = 256_000;
const DIRECT_ACCESS_DRAIN_BATCH_LIMIT: usize = 512;

static GATEWAY_ACCESS_SINK: OnceLock<DirectAccessSender> = OnceLock::new();
static BYPASS_ACCESS_SINK: OnceLock<DirectAccessSender> = OnceLock::new();
static BILLING_ACCESS_SINK: OnceLock<DirectAccessSender> = OnceLock::new();

enum DirectAccessMsg {
    Line(Vec<u8>),
    Flush(SyncSender<()>),
    Shutdown,
}

#[derive(Clone)]
struct DirectAccessSender {
    tx: SyncSender<DirectAccessMsg>,
}

impl DirectAccessSender {
    fn try_emit(
        &self,
        canonical_target: &'static str,
        event: &crate::logging::AccessLogEvent,
    ) -> bool {
        let Some(line) = format_direct_access_line(canonical_target, event) else {
            return true;
        };
        match self.tx.try_send(DirectAccessMsg::Line(line)) {
            Ok(()) => true,
            Err(TrySendError::Full(_)) => {
                crate::log_writer_metrics::inc_logs_dropped("access", "channel_full");
                true
            }
            Err(TrySendError::Disconnected(_)) => false,
        }
    }

    fn flush(&self, timeout: Duration) {
        let (ack_tx, ack_rx) = sync_channel(1);
        if self.tx.send(DirectAccessMsg::Flush(ack_tx)).is_ok() {
            let _ = ack_rx.recv_timeout(timeout);
        }
    }
}

struct DirectAccessGuard {
    tx: SyncSender<DirectAccessMsg>,
    handle: Option<std::thread::JoinHandle<()>>,
}

impl Drop for DirectAccessGuard {
    fn drop(&mut self) {
        let _ = self.tx.send(DirectAccessMsg::Shutdown);
        if let Some(handle) = self.handle.take() {
            let _ = handle.join();
        }
    }
}

fn format_direct_access_line(
    canonical_target: &'static str,
    event: &crate::logging::AccessLogEvent,
) -> Option<Vec<u8>> {
    let ts = chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Micros, true);
    let mut buf = Vec::with_capacity(1024);
    buf.extend_from_slice(b"{\"timestamp\":\"");
    buf.extend_from_slice(ts.as_bytes());
    buf.extend_from_slice(b"\",\"level\":\"INFO\",\"target\":\"");
    buf.extend_from_slice(canonical_target.as_bytes());
    buf.extend_from_slice(b"\",\"fields\":");
    serde_json::to_writer(&mut buf, event).ok()?;
    buf.extend_from_slice(b"}\n");
    Some(buf)
}

fn direct_access_slot(target: &str) -> Option<&'static OnceLock<DirectAccessSender>> {
    match target {
        "gateway.access" => Some(&GATEWAY_ACCESS_SINK),
        "mazbri-bypass.access" => Some(&BYPASS_ACCESS_SINK),
        "billing.access" => Some(&BILLING_ACCESS_SINK),
        _ => None,
    }
}

pub(crate) fn try_emit_direct_access_log(
    canonical_target: &'static str,
    event: &crate::logging::AccessLogEvent,
) -> bool {
    direct_access_slot(canonical_target)
        .and_then(OnceLock::get)
        .is_some_and(|sender| sender.try_emit(canonical_target, event))
}

/// Flushes all active direct access-log writers (`gateway.access`,
/// `mazbri-bypass.access`, `billing.access`).
pub fn flush_access_logs() {
    for slot in [
        &GATEWAY_ACCESS_SINK,
        &BYPASS_ACCESS_SINK,
        &BILLING_ACCESS_SINK,
    ] {
        if let Some(sender) = slot.get() {
            sender.flush(Duration::from_secs(2));
        }
    }
}

fn handle_direct_access_msg(msg: DirectAccessMsg, writer: &mut DailyRollingWriter) -> bool {
    match msg {
        DirectAccessMsg::Line(bytes) => {
            let _ = writer.write_all(&bytes);
            false
        }
        DirectAccessMsg::Flush(ack_tx) => {
            let _ = writer.flush();
            let _ = ack_tx.send(());
            false
        }
        DirectAccessMsg::Shutdown => true,
    }
}

fn run_direct_access_writer(rx: &Receiver<DirectAccessMsg>, mut writer: DailyRollingWriter) {
    while let Ok(first) = rx.recv() {
        let mut should_shutdown = handle_direct_access_msg(first, &mut writer);
        if !should_shutdown {
            for _ in 0..DIRECT_ACCESS_DRAIN_BATCH_LIMIT {
                match rx.try_recv() {
                    Ok(msg) => {
                        if handle_direct_access_msg(msg, &mut writer) {
                            should_shutdown = true;
                            break;
                        }
                    }
                    Err(TryRecvError::Empty) => break,
                    Err(TryRecvError::Disconnected) => {
                        should_shutdown = true;
                        break;
                    }
                }
            }
        }
        let _ = writer.flush();
        if should_shutdown {
            break;
        }
    }
    let _ = writer.flush();
}

fn spawn_direct_access_writer(
    log_dir: &Path,
    route_file: &str,
) -> io::Result<(DirectAccessSender, DirectAccessGuard)> {
    let (tx, rx) = sync_channel(DIRECT_ACCESS_CHANNEL_CAPACITY);
    let writer = DailyRollingWriter::new(log_dir.to_path_buf(), route_file.to_string());
    let handle = std::thread::Builder::new()
        .name("direct-access-log-writer".to_string())
        .spawn(move || run_direct_access_writer(&rx, writer))?;
    Ok((
        DirectAccessSender { tx: tx.clone() },
        DirectAccessGuard {
            tx,
            handle: Some(handle),
        },
    ))
}

#[derive(Default)]
struct FileWriterGuards {
    appender: Vec<WorkerGuard>,
    direct_access: Vec<DirectAccessGuard>,
}

type FileLoggingHandles = (
    FileWriterGuards,
    Option<tokio::task::JoinHandle<()>>,
    Option<oneshot::Sender<()>>,
);
fn set_service_name(name: &str) {
    let _ = SERVICE_NAME.set(name.to_string());
}
pub struct LogGuard {
    _guards: FileWriterGuards,
    _cleanup_task: Option<tokio::task::JoinHandle<()>>,
    _cleanup_shutdown: Option<oneshot::Sender<()>>,
    _otlp: Option<crate::otlp::OtlpGuard>,
}
impl LogGuard {
    #[must_use]
    pub fn none() -> Self {
        Self {
            _guards: FileWriterGuards::default(),
            _cleanup_task: None,
            _cleanup_shutdown: None,
            _otlp: None,
        }
    }
}
#[derive(Debug, Clone)]
pub struct LogRoute {
    suffix: String,
    include_targets: Vec<String>,
    exclude_targets: Vec<String>,
    include_levels: Vec<Level>,
    exclude_levels: Vec<Level>,
}
impl LogRoute {
    pub fn new(suffix: impl Into<String>) -> Self {
        Self {
            suffix: suffix.into(),
            include_targets: Vec::new(),
            exclude_targets: Vec::new(),
            include_levels: Vec::new(),
            exclude_levels: Vec::new(),
        }
    }
    #[must_use]
    pub fn include_target(mut self, target: impl Into<String>) -> Self {
        self.include_targets.push(target.into());
        self
    }
    #[must_use]
    pub fn exclude_target(mut self, target: impl Into<String>) -> Self {
        self.exclude_targets.push(target.into());
        self
    }
    #[must_use]
    pub fn include_level(mut self, level: Level) -> Self {
        self.include_levels.push(level);
        self
    }
    #[must_use]
    pub fn exclude_level(mut self, level: Level) -> Self {
        self.exclude_levels.push(level);
        self
    }
    fn basename_for(&self, base_name: &str) -> String {
        if self.suffix.is_empty() {
            base_name.to_string()
        } else {
            format!("{}.{}", base_name, self.suffix)
        }
    }
    fn matches(&self, metadata: &tracing::Metadata<'_>) -> bool {
        let target = metadata.target();
        let level = *metadata.level();
        if !self.include_targets.is_empty()
            && !self.include_targets.iter().any(|item| item == target)
        {
            return false;
        }
        if self.exclude_targets.iter().any(|item| item == target) {
            return false;
        }
        if !self.include_levels.is_empty() && !self.include_levels.contains(&level) {
            return false;
        }
        if self.exclude_levels.contains(&level) {
            return false;
        }
        true
    }
}
/// # Errors
///
/// 底层依赖（数据库、网络、序列化或参数校验）失败时返回错误。
pub fn init_tracing_with_service(
    config: &crate::config::TracingConfig,
    service_name: &str,
) -> Result<LogGuard> {
    init_tracing_with_routes(config, service_name, &[])
}
/// # Errors
///
/// 底层依赖（数据库、网络、序列化或参数校验）失败时返回错误。
pub fn init_tracing_with_routes(
    config: &crate::config::TracingConfig,
    service_name: &str,
    routes: &[LogRoute],
) -> Result<LogGuard> {
    set_service_name(service_name);
    crate::trace_propagation::install_global_propagator();
    let env_filter = EnvFilter::try_from_default_env()
        .unwrap_or_else(|_| EnvFilter::new(format!("{},tarpc=warn", config.level)));

    // OTLP is optional: missing/empty endpoint keeps log + Prometheus only.
    // Init failure must not block process start — fall back to log-only tracing.
    // Export path: OTLP/HTTP to the Vector receiver, which forwards to GreptimeDB.
    let (otlp_tracer, otlp_guard) = match config
        .otel_endpoint
        .as_deref()
        .map(str::trim)
        .filter(|endpoint| !endpoint.is_empty())
    {
        Some(endpoint) => {
            let options = crate::otlp::OtlpExportOptions {
                endpoint,
                service_name,
                sample_ratio: config.otel_sample_ratio,
                trust_remote_sampled: config.trust_remote_sampled,
                batch: crate::otlp::OtlpBatchOptions {
                    max_queue_size: config.otel_max_queue_size,
                    max_export_batch_size: config.otel_max_export_batch_size,
                    scheduled_delay: Duration::from_millis(config.otel_scheduled_delay_ms),
                },
            };
            match crate::otlp::build_otlp_tracer(options) {
                // Subscriber is not up yet. A success notice on stderr is captured by
                // run.sh into *-err.log and looks like a GreptimeDB failure.
                Ok((tracer, guard)) => (Some(tracer), Some(guard)),
                Err(error) => {
                    eprintln!("OTLP init failed (continuing without export): {error:#}");
                    (None, None)
                }
            }
        }
        None => (None, None),
    };

    let (guard, cleanup_task, cleanup_shutdown) = if config.rotation_enabled {
        setup_file_logging(config, service_name, &env_filter, routes, otlp_tracer)?
    } else {
        setup_console_only(
            &config.format,
            service_name,
            env_filter,
            otlp_tracer,
            config.otel_debug_attrs,
        )
    };
    // 所有服务入口都经由这里初始化日志，因此在此统一安装 panic 策略：
    // 请求范围内的 panic 可恢复，其余 panic 终止进程（见 `panic_policy`）。
    crate::panic_policy::install(service_name, panic_fallback_file(config, service_name));
    Ok(LogGuard {
        _guards: guard,
        _cleanup_task: cleanup_task,
        _cleanup_shutdown: cleanup_shutdown,
        _otlp: otlp_guard,
    })
}
fn resolve_log_instance_id() -> Option<String> {
    resolve_log_instance_id_with(|key| std::env::var(key).ok(), Some(std::process::id()))
}
fn resolve_log_instance_id_with(
    env_lookup: impl Fn(&str) -> Option<String>,
    _pid: Option<u32>,
) -> Option<String> {
    [
        env_lookup(LOG_INSTANCE_ENV),
        env_lookup(POD_NAME_ENV),
        env_lookup(HOSTNAME_ENV),
    ]
    .into_iter()
    .flatten()
    .map(|value| value.trim().to_string())
    .find(|value| !value.is_empty())
}
fn resolve_log_dir(config: &crate::config::TracingConfig) -> PathBuf {
    if Path::new(&config.log_dir).is_absolute() {
        PathBuf::from(&config.log_dir)
    } else {
        PathBuf::from("/tmp").join(&config.log_dir)
    }
}
/// 致命 panic 的 JSONL 兜底文件；仅在启用文件日志时使用（与普通日志同目录）。
fn panic_fallback_file(
    config: &crate::config::TracingConfig,
    service_name: &str,
) -> Option<PathBuf> {
    config.rotation_enabled.then(|| {
        resolve_log_dir(config).join(format!("{}-panic.jsonl", base_log_name(service_name)))
    })
}
fn base_log_name(service_name: &str) -> String {
    match resolve_log_instance_id() {
        Some(instance_id) => {
            let expected_prefix = format!("{service_name}-");
            if instance_id.starts_with(&expected_prefix) {
                instance_id
            } else {
                format!("{service_name}.{instance_id}")
            }
        }
        None => service_name.to_string(),
    }
}
fn setup_file_logging(
    config: &crate::config::TracingConfig,
    service_name: &str,
    env_filter: &EnvFilter,
    routes: &[LogRoute],
    otlp_tracer: Option<opentelemetry_sdk::trace::Tracer>,
) -> Result<FileLoggingHandles> {
    let log_dir_buf = resolve_log_dir(config);
    let log_dir = log_dir_buf.as_path();
    fs::create_dir_all(log_dir)?;
    let base_name = base_log_name(service_name);
    let basenames = collect_log_basenames(&base_name, routes);
    for basename in &basenames {
        rotate_old_log_if_needed(log_dir, basename)?;
    }
    let guards = if config.format == "json" {
        setup_json_layers(log_dir, &base_name, env_filter, routes, otlp_tracer, config)?
    } else {
        setup_pretty_layers(
            log_dir,
            &base_name,
            env_filter,
            routes,
            otlp_tracer,
            config.otel_debug_attrs,
        )?
    };
    let log_dir_path = log_dir.to_path_buf();
    let basenames_for_task = basenames.clone();
    let config_format = config.format.clone();
    let config_log_dir = config.log_dir.clone();
    let (shutdown_tx, mut shutdown_rx) = oneshot::channel::<()>();
    tracing::info!(
        service = service_name,
        instance_id = resolve_log_instance_id().as_deref().unwrap_or(""),
        base_name = base_name,
        "Logging initialized: dir={}, service={}, current_logs={:?}, format={}",
        config_log_dir,
        service_name,
        basenames
            .iter()
            .map(|name| format!("{name}.log"))
            .collect::<Vec<_>>(),
        config_format
    );
    let cleanup_task = spawn(async move {
        check_and_rotate_logs(&log_dir_path, &basenames_for_task);
        cleanup_rotated_logs(&log_dir_path);
        let mut timer = interval(Duration::from_secs(600));
        timer.tick().await;
        loop {
            tokio::select! {
                biased; _ = & mut shutdown_rx => {
                tracing::info!("Log cleanup task received shutdown signal"); break; } _ =
                timer.tick() => {
                    check_and_rotate_logs(&log_dir_path, &basenames_for_task);
                    cleanup_rotated_logs(&log_dir_path);
                }
            }
        }
        tracing::info!("Log cleanup task stopped");
    });
    Ok((guards, Some(cleanup_task), Some(shutdown_tx)))
}
/// Console (stdout) JSON layers.
///
/// stdout is written through a dedicated non-blocking appender thread: writing
/// `io::stdout` directly from tokio workers serialises every worker on the
/// process-wide `Stdout` lock and blocks them in `write(2)` whenever the docker
/// log pipe applies backpressure (observed: all 8 workers parked 130-250ms).
/// The appender is lossy, so a slow consumer drops lines instead of stalling.
fn is_excluded_from_json_console(
    dedicated_target_routes: &[LogRoute],
    metadata: &tracing::Metadata<'_>,
) -> bool {
    dedicated_target_routes
        .iter()
        .any(|route| route.matches(metadata))
}

fn json_console_layers(
    env_filter: &EnvFilter,
    routes: &[LogRoute],
    guards: &mut Vec<WorkerGuard>,
) -> Vec<Box<dyn Layer<Registry> + Send + Sync>> {
    let (stdout_writer, stdout_guard) =
        tracing_appender::non_blocking::NonBlockingBuilder::default()
            .lossy(true)
            .thread_name("stdout-log-appender")
            .finish(io::stdout());
    guards.push(stdout_guard);
    let dedicated_info: Vec<LogRoute> = routes
        .iter()
        .filter(|route| !route.include_targets.is_empty())
        .cloned()
        .collect();
    let dedicated_debug = dedicated_info.clone();
    let console_info_filter = env_filter.clone().and(filter_fn(move |metadata| {
        *metadata.level() <= Level::INFO
            && !is_excluded_from_json_console(&dedicated_info, metadata)
    }));
    let console_debug_filter = env_filter.clone().and(filter_fn(move |metadata| {
        *metadata.level() >= Level::DEBUG
            && !is_excluded_from_json_console(&dedicated_debug, metadata)
    }));

    let console_layer_info =
        json_layer(stdout_writer.clone(), false).with_filter(console_info_filter);

    let console_layer_debug =
        json_layer(stdout_writer.clone(), true).with_filter(console_debug_filter);
    vec![console_layer_info.boxed(), console_layer_debug.boxed()]
}
fn non_blocking_file_writer(
    writer: DailyRollingWriter,
) -> (tracing_appender::non_blocking::NonBlocking, WorkerGuard) {
    tracing_appender::non_blocking::NonBlockingBuilder::default()
        .buffered_lines_limit(256_000)
        .lossy(true)
        .finish(writer)
}

fn is_info_enabled_without_rust_log(level_cfg: &str) -> bool {
    std::env::var_os("RUST_LOG").is_none()
        && matches!(
            level_cfg.trim().to_ascii_lowercase().as_str(),
            "info" | "debug" | "trace"
        )
}

fn route_matches_info_target(route: &LogRoute, target: &str) -> bool {
    let target_ok =
        route.include_targets.is_empty() || route.include_targets.iter().any(|item| item == target);
    let level_ok = route.include_levels.is_empty() || route.include_levels.contains(&Level::INFO);
    target_ok
        && !route.exclude_targets.iter().any(|item| item == target)
        && level_ok
        && !route.exclude_levels.contains(&Level::INFO)
}

fn claim_direct_access_slots(
    route: &LogRoute,
    prior_routes: &[LogRoute],
    claimed: &mut Vec<&'static str>,
) -> Option<Vec<&'static OnceLock<DirectAccessSender>>> {
    if route.include_targets.is_empty()
        || !route.exclude_targets.is_empty()
        || !route.include_levels.is_empty()
        || !route.exclude_levels.is_empty()
    {
        return None;
    }
    let mut slots = Vec::with_capacity(route.include_targets.len());
    let mut local_targets = Vec::with_capacity(route.include_targets.len());
    for target in &route.include_targets {
        let (canonical, slot) = match target.as_str() {
            "gateway.access" => ("gateway.access", &GATEWAY_ACCESS_SINK),
            "mazbri-bypass.access" => ("mazbri-bypass.access", &BYPASS_ACCESS_SINK),
            "billing.access" => ("billing.access", &BILLING_ACCESS_SINK),
            _ => return None,
        };
        if slot.get().is_some()
            || claimed.contains(&canonical)
            || local_targets.contains(&canonical)
            || prior_routes
                .iter()
                .any(|prior| route_matches_info_target(prior, canonical))
        {
            return None;
        }
        local_targets.push(canonical);
        slots.push(slot);
    }
    claimed.extend(local_targets);
    Some(slots)
}

fn build_json_route_layer_pair(
    writer: tracing_appender::non_blocking::NonBlocking,
    env_filter: &EnvFilter,
    route: &LogRoute,
    prior_routes: &[LogRoute],
) -> [Box<dyn Layer<Registry> + Send + Sync>; 2] {
    let prior_routes_info = prior_routes.to_vec();
    let prior_routes_debug = prior_routes.to_vec();
    let route_filter_info = route.clone();
    let route_filter_debug = route.clone();
    let is_dedicated_target_route = !route.include_targets.is_empty();

    let info_filter = filter_fn(move |metadata| {
        *metadata.level() <= Level::INFO
            && route_filter_info.matches(metadata)
            && !prior_routes_info
                .iter()
                .any(|prior| prior.matches(metadata))
    });
    let debug_filter = filter_fn(move |metadata| {
        *metadata.level() >= Level::DEBUG
            && route_filter_debug.matches(metadata)
            && !prior_routes_debug
                .iter()
                .any(|prior| prior.matches(metadata))
    });

    if is_dedicated_target_route {
        [
            json_target_route_layer(writer.clone(), false)
                .with_filter(env_filter.clone())
                .with_filter(info_filter)
                .boxed(),
            json_target_route_layer(writer, true)
                .with_filter(env_filter.clone())
                .with_filter(debug_filter)
                .boxed(),
        ]
    } else {
        [
            json_layer(writer.clone(), false)
                .with_filter(env_filter.clone())
                .with_filter(info_filter)
                .boxed(),
            json_layer(writer, true)
                .with_filter(env_filter.clone())
                .with_filter(debug_filter)
                .boxed(),
        ]
    }
}

fn setup_json_layers(
    log_dir: &Path,
    base_name: &str,
    env_filter: &EnvFilter,
    routes: &[LogRoute],
    otlp_tracer: Option<opentelemetry_sdk::trace::Tracer>,
    config: &crate::config::TracingConfig,
) -> Result<FileWriterGuards> {
    let (default_writer, default_guard) = non_blocking_file_writer(DailyRollingWriter::new(
        log_dir.to_path_buf(),
        base_name.to_string(),
    ));
    let default_filter_routes_info = routes.to_vec();
    let default_filter_routes_debug = routes.to_vec();
    let default_info_filter = env_filter.clone().and(filter_fn(move |metadata| {
        *metadata.level() <= Level::INFO
            && !default_filter_routes_info
                .iter()
                .any(|route| route.matches(metadata))
    }));
    let default_debug_filter = env_filter.clone().and(filter_fn(move |metadata| {
        *metadata.level() >= Level::DEBUG
            && !default_filter_routes_debug
                .iter()
                .any(|route| route.matches(metadata))
    }));

    let mut guards = FileWriterGuards {
        appender: vec![default_guard],
        direct_access: Vec::new(),
    };
    let mut file_layers: Vec<Box<dyn Layer<Registry> + Send + Sync>> = vec![
        json_layer(default_writer.clone(), false)
            .with_filter(default_info_filter)
            .boxed(),
        json_layer(default_writer, true)
            .with_filter(default_debug_filter)
            .boxed(),
    ];
    let allow_direct = is_info_enabled_without_rust_log(&config.level);
    let mut claimed_direct = Vec::new();
    let mut pending_direct = Vec::new();
    for (index, route) in routes.iter().enumerate() {
        let route_file = route.basename_for(base_name);
        if allow_direct
            && let Some(slots) =
                claim_direct_access_slots(route, &routes[..index], &mut claimed_direct)
        {
            pending_direct.push((route_file, slots));
            continue;
        }
        let (writer, guard) =
            non_blocking_file_writer(DailyRollingWriter::new(log_dir.to_path_buf(), route_file));
        guards.appender.push(guard);
        file_layers.extend(build_json_route_layer_pair(
            writer,
            env_filter,
            route,
            &routes[..index],
        ));
    }
    file_layers.extend(json_console_layers(
        env_filter,
        routes,
        &mut guards.appender,
    ));
    let otel_layer = otlp_tracer.map(|t| build_filtered_otel_layer(t, config.otel_debug_attrs));
    Registry::default()
        .with(file_layers)
        .with(otel_layer)
        .try_init()?;
    for (route_file, slots) in pending_direct {
        let (sender, direct_guard) = spawn_direct_access_writer(log_dir, &route_file)?;
        for slot in slots {
            let _ = slot.set(sender.clone());
        }
        guards.direct_access.push(direct_guard);
    }
    Ok(guards)
}
fn setup_pretty_layers(
    log_dir: &Path,
    base_name: &str,
    env_filter: &EnvFilter,
    routes: &[LogRoute],
    otlp_tracer: Option<opentelemetry_sdk::trace::Tracer>,
    otel_debug_attrs: bool,
) -> Result<FileWriterGuards> {
    let console_layer = fmt::layer()
        .with_writer(io::stdout)
        .with_target(true)
        .with_filter(env_filter.clone());
    let (default_writer, default_guard) = non_blocking_file_writer(DailyRollingWriter::new(
        log_dir.to_path_buf(),
        base_name.to_string(),
    ));
    let default_filter_routes = routes.to_vec();
    let default_layer = fmt::layer()
        .with_writer(default_writer)
        .with_ansi(false)
        .with_target(true)
        .with_filter(env_filter.clone())
        .with_filter(filter_fn(move |metadata| {
            !default_filter_routes
                .iter()
                .any(|route| route.matches(metadata))
        }));
    let mut guards = vec![default_guard];
    let mut file_layers: Vec<Box<dyn Layer<Registry> + Send + Sync>> = vec![default_layer.boxed()];
    for (index, route) in routes.iter().cloned().enumerate() {
        let route_file = route.basename_for(base_name);
        let (writer, guard) =
            non_blocking_file_writer(DailyRollingWriter::new(log_dir.to_path_buf(), route_file));
        guards.push(guard);
        let prior_routes = routes[..index].to_vec();
        let route_filter = route.clone();
        let layer = fmt::layer()
            .with_writer(writer)
            .with_ansi(false)
            .with_target(true)
            .with_filter(env_filter.clone())
            .with_filter(filter_fn(move |metadata| {
                route_filter.matches(metadata)
                    && !prior_routes.iter().any(|prior| prior.matches(metadata))
            }));
        file_layers.push(layer.boxed());
    }
    let otel_layer = otlp_tracer.map(|t| build_filtered_otel_layer(t, otel_debug_attrs));
    let subscriber = Registry::default()
        .with(file_layers)
        .with(console_layer)
        .with(otel_layer);
    subscriber.try_init()?;
    Ok(FileWriterGuards {
        appender: guards,
        direct_access: Vec::new(),
    })
}
const LOG_BUF_WRITER_CAPACITY: usize = 64 * 1024;
const MAX_LOG_FILE_BYTES: u64 = 256 * 1024 * 1024;
const MAX_FALLBACK_FILE_BYTES: u64 = 64 * 1024 * 1024;
const ROTATED_LOG_RETENTION_SECS: u64 = 24 * 3600;
const ROTATED_LOG_DIR_MAX_BYTES: u64 = 4 * 1024 * 1024 * 1024;

struct DailyRollingWriter {
    log_dir: PathBuf,
    service_name: String,
    current_file: Option<BufWriter<File>>,
    current_date: String,
    current_size: u64,
    rotate_seq: u32,
    pending_rotate: bool,
    writes_since_check: u64,
    last_check: std::time::Instant,
}
impl DailyRollingWriter {
    fn new(log_dir: PathBuf, service_name: String) -> Self {
        Self {
            log_dir,
            service_name,
            current_file: None,
            current_date: String::new(),
            current_size: 0,
            rotate_seq: 0,
            pending_rotate: false,
            writes_since_check: 0,
            last_check: std::time::Instant::now(),
        }
    }
    fn open_active_file(&mut self, today: String) -> io::Result<()> {
        let path = self.log_dir.join(format!("{}.log", self.service_name));
        let file = OpenOptions::new().create(true).append(true).open(&path)?;
        let size = file.metadata().map_or(0, |m| m.len());
        self.current_file = Some(BufWriter::with_capacity(LOG_BUF_WRITER_CAPACITY, file));
        self.current_date = today;
        self.current_size = size;
        self.pending_rotate = false;
        Ok(())
    }
    fn rotate_current_file(&mut self, today: String) -> io::Result<()> {
        if let Some(mut writer) = self.current_file.take() {
            let _ = writer.flush();
        }
        let active_path = self.log_dir.join(format!("{}.log", self.service_name));
        if active_path.exists() {
            self.rotate_seq = self.rotate_seq.wrapping_add(1);
            let stamp = chrono::Local::now().format("%Y%m%d-%H%M%S-%3f");
            let rotated_path = self.log_dir.join(format!(
                "{}.{}-{:04}.log",
                self.service_name, stamp, self.rotate_seq
            ));
            let _ = fs::rename(&active_path, &rotated_path);
        }
        self.open_active_file(today)
    }
    fn ensure_open(&mut self) -> io::Result<()> {
        if self.current_file.is_none() {
            let today = chrono::Local::now().format("%Y-%m-%d").to_string();
            return self.open_active_file(today);
        }
        if self.current_size >= MAX_LOG_FILE_BYTES {
            self.pending_rotate = true;
            return Ok(());
        }
        self.writes_since_check += 1;
        if self.writes_since_check < 1000
            && self.last_check.elapsed() < std::time::Duration::from_secs(1)
        {
            return Ok(());
        }
        self.writes_since_check = 0;
        self.last_check = std::time::Instant::now();
        let today = chrono::Local::now().format("%Y-%m-%d").to_string();
        if self.current_date != today {
            self.pending_rotate = true;
        }
        Ok(())
    }
}
impl io::Write for DailyRollingWriter {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.ensure_open()?;
        let written = self
            .current_file
            .as_mut()
            .ok_or_else(|| {
                io::Error::new(
                    io::ErrorKind::NotConnected,
                    "no file handle open after ensure_open",
                )
            })?
            .write(buf)?;
        self.current_size = self.current_size.saturating_add(written as u64);
        // Only rotate at a complete newline boundary so multi-write JSON lines are never split.
        if (self.pending_rotate || self.current_size >= MAX_LOG_FILE_BYTES) && buf.ends_with(b"\n")
        {
            let today = chrono::Local::now().format("%Y-%m-%d").to_string();
            let _ = self.rotate_current_file(today);
        }
        Ok(written)
    }
    fn flush(&mut self) -> io::Result<()> {
        match self.current_file.as_mut() {
            Some(writer) => writer.flush(),
            None => Ok(()),
        }
    }
}
fn rotate_old_log_if_needed(log_dir: &Path, service_name: &str) -> io::Result<()> {
    let current_log_path = log_dir.join(format!("{service_name}.log"));
    if !current_log_path.exists() {
        return Ok(());
    }
    if let Ok(metadata) = fs::metadata(&current_log_path)
        && let Ok(modified) = metadata.modified()
    {
        let file_datetime: chrono::DateTime<chrono::Local> = modified.into();
        let file_date = file_datetime.format("%Y-%m-%d").to_string();
        let today = chrono::Local::now().format("%Y-%m-%d").to_string();
        if file_date != today {
            let dated_path = log_dir.join(format!("{service_name}.{file_date}.log"));
            fs::rename(&current_log_path, &dated_path)?;
            tracing::info!(
                "Rotated old log at startup: {:?} -> {:?}",
                current_log_path,
                dated_path
            );
        }
    }
    Ok(())
}
fn setup_console_only(
    format: &str,
    service_name: &str,
    env_filter: EnvFilter,
    otlp_tracer: Option<opentelemetry_sdk::trace::Tracer>,
    otel_debug_attrs: bool,
) -> FileLoggingHandles {
    if format == "json" {
        let console_info_filter = env_filter
            .clone()
            .and(filter_fn(|metadata| *metadata.level() <= Level::INFO));
        let console_debug_filter = env_filter
            .clone()
            .and(filter_fn(|metadata| *metadata.level() >= Level::DEBUG));

        let console_layer_info = json_layer(io::stdout, false).with_filter(console_info_filter);

        let console_layer_debug = json_layer(io::stdout, true).with_filter(console_debug_filter);

        let otel_layer = otlp_tracer.map(|t| build_filtered_otel_layer(t, otel_debug_attrs));
        let subscriber = Registry::default()
            .with(console_layer_info)
            .with(console_layer_debug)
            .with(otel_layer);
        let _ = subscriber.try_init();
    } else {
        let console_layer = fmt::layer()
            .with_writer(io::stdout)
            .with_target(true)
            .with_filter(env_filter);
        let otel_layer = otlp_tracer.map(|t| build_filtered_otel_layer(t, otel_debug_attrs));
        let subscriber = Registry::default().with(console_layer).with(otel_layer);
        let _ = subscriber.try_init();
    }
    tracing::info!(
        service = service_name,
        "Console logging initialized: service={}, format={}",
        service_name,
        format
    );
    (FileWriterGuards::default(), None, None)
}
fn check_and_rotate_logs(log_dir: &Path, basenames: &[String]) {
    for basename in basenames {
        check_and_rotate_log(log_dir, basename);
    }
}
fn check_and_rotate_log(log_dir: &Path, basename: &str) {
    let today = chrono::Local::now().format("%Y-%m-%d").to_string();
    let current_log_path = log_dir.join(format!("{basename}.log"));
    if current_log_path.exists()
        && let Ok(metadata) = fs::metadata(&current_log_path)
        && let Ok(modified) = metadata.modified()
    {
        let file_datetime: chrono::DateTime<chrono::Local> = modified.into();
        let file_date = file_datetime.format("%Y-%m-%d").to_string();
        if file_date != today {
            let dated_path = log_dir.join(format!("{basename}.{file_date}.log"));
            if fs::rename(&current_log_path, &dated_path).is_ok() {
                tracing::info!("Rotated log: {:?} -> {:?}", current_log_path, dated_path);
            }
        }
    }
}
fn is_active_fallback_jsonl(file_name: &str) -> bool {
    file_name.ends_with("-audit-fallback.jsonl") || file_name.ends_with("-panic.jsonl")
}

fn is_rotated_fallback_shard(file_name: &str) -> bool {
    let Some(stem) = file_name.strip_suffix(".jsonl") else {
        return false;
    };
    let Some((prefix, last_seg)) = stem.rsplit_once('.') else {
        return false;
    };
    (prefix.ends_with("-audit-fallback") || prefix.ends_with("-panic"))
        && last_seg.len() >= 10
        && last_seg.as_bytes()[0..4].iter().all(u8::is_ascii_digit)
}

fn is_rotated_log_shard(file_name: &str) -> bool {
    if is_active_fallback_jsonl(file_name) {
        return false;
    }
    if is_rotated_fallback_shard(file_name) {
        return true;
    }
    let Some(stem) = file_name.strip_suffix(".log") else {
        return false;
    };
    let Some((_, last_seg)) = stem.rsplit_once('.') else {
        return false;
    };
    // Matches YYYY-MM-DD or YYYYMMDD-HHMMSS-mmm-seq
    last_seg.len() >= 10 && last_seg.as_bytes()[0..4].iter().all(u8::is_ascii_digit)
}

fn rotate_oversized_fallback_files(log_dir: &Path, max_fallback_bytes: u64) {
    let Ok(entries) = fs::read_dir(log_dir) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if !path.is_file() {
            continue;
        }
        let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
            continue;
        };
        if !is_active_fallback_jsonl(name) {
            continue;
        }
        let Ok(meta) = entry.metadata() else {
            continue;
        };
        if meta.len() < max_fallback_bytes {
            continue;
        }
        let Some(stem) = name.strip_suffix(".jsonl") else {
            continue;
        };
        let stamp = chrono::Local::now().format("%Y%m%d-%H%M%S-%3f");
        let rotated_path = log_dir.join(format!("{stem}.{stamp}.jsonl"));
        if fs::rename(&path, &rotated_path).is_ok() {
            tracing::info!(
                from = %path.display(),
                to = %rotated_path.display(),
                bytes = meta.len(),
                "Archived oversized fallback JSONL file"
            );
        }
    }
}

fn cleanup_rotated_logs(log_dir: &Path) {
    cleanup_rotated_logs_with_limits(
        log_dir,
        ROTATED_LOG_RETENTION_SECS,
        ROTATED_LOG_DIR_MAX_BYTES,
        MAX_FALLBACK_FILE_BYTES,
    );
}

fn cleanup_rotated_logs_with_limits(
    log_dir: &Path,
    retention_secs: u64,
    dir_max_bytes: u64,
    max_fallback_bytes: u64,
) {
    rotate_oversized_fallback_files(log_dir, max_fallback_bytes);
    let Ok(entries) = fs::read_dir(log_dir) else {
        return;
    };
    let now = SystemTime::now();
    let max_age = Duration::from_secs(retention_secs);
    let mut kept: Vec<(SystemTime, u64, PathBuf)> = Vec::new();
    let mut active_bytes: u64 = 0;
    for entry in entries.flatten() {
        let path = entry.path();
        if !path.is_file() {
            continue;
        }
        let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
            continue;
        };
        let Ok(meta) = entry.metadata() else {
            continue;
        };
        if !is_rotated_log_shard(name) {
            // 计入当前活动日志文件大小，但不删除活动文件。
            active_bytes = active_bytes.saturating_add(meta.len());
            continue;
        }
        let mtime = meta.modified().unwrap_or(SystemTime::UNIX_EPOCH);
        if now.duration_since(mtime).unwrap_or_default() > max_age {
            let _ = fs::remove_file(&path);
            continue;
        }
        kept.push((mtime, meta.len(), path));
    }
    let rotated_bytes: u64 = kept.iter().map(|(_, sz, _)| *sz).sum();
    let mut total_bytes = active_bytes.saturating_add(rotated_bytes);
    if total_bytes > dir_max_bytes {
        kept.sort_by_key(|(mtime, _, _)| *mtime);
        for (_, sz, path) in kept {
            if total_bytes <= dir_max_bytes {
                break;
            }
            if fs::remove_file(&path).is_ok() {
                total_bytes = total_bytes.saturating_sub(sz);
            }
        }
    }
}

fn collect_log_basenames(base_name: &str, routes: &[LogRoute]) -> Vec<String> {
    let mut basenames = vec![base_name.to_string()];
    for route in routes {
        let route_file = route.basename_for(base_name);
        if !basenames.contains(&route_file) {
            basenames.push(route_file);
        }
    }
    basenames
}

#[cfg(test)]
mod rotation_tests {
    use super::*;

    #[test]
    fn cleanup_counts_active_logs_without_deleting_them_and_rotates_oversized_fallback() {
        let dir = std::env::temp_dir().join(format!(
            "mazbri-telemetry-cleanup-test-{}",
            uuid::Uuid::new_v4()
        ));
        fs::create_dir_all(&dir).expect("mkdir");

        // Active log (600B) + rotated shard (500B) > 1000B limit -> rotated shard must be deleted, active preserved.
        let active = dir.join("mazbri-gateway.log");
        let rotated = dir.join("mazbri-gateway.2026-12-06.log");
        let fallback = dir.join("mazbri-gateway-panic.jsonl");
        fs::write(&active, vec![b'a'; 600]).expect("write active");
        fs::write(&rotated, vec![b'r'; 500]).expect("write rotated");
        fs::write(&fallback, vec![b'p'; 200]).expect("write fallback");

        cleanup_rotated_logs_with_limits(&dir, 86_400, 1_000, 150);

        assert!(active.exists(), "active log must never be deleted");
        assert!(
            !rotated.exists(),
            "rotated shard must be evicted because active + rotated exceeded cap"
        );
        assert!(
            !fallback.exists(),
            "oversized fallback jsonl must be archive-rotated"
        );

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn fallback_shard_classifier_distinguishes_active_and_archived() {
        assert!(!is_rotated_log_shard("mgmt-audit-fallback.jsonl"));
        assert!(!is_rotated_log_shard("mazbri-gateway-panic.jsonl"));
        assert!(is_rotated_log_shard(
            "mgmt-audit-fallback.20261206-120000-001.jsonl"
        ));
        assert!(is_rotated_log_shard(
            "mazbri-gateway-panic.20261206-120000-001.jsonl"
        ));
    }

    #[derive(Clone, Default)]
    struct VecMakeWriter(std::sync::Arc<std::sync::Mutex<Vec<u8>>>);

    struct VecWriter(std::sync::Arc<std::sync::Mutex<Vec<u8>>>);

    impl io::Write for VecWriter {
        fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
            self.0
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .extend_from_slice(buf);
            Ok(buf.len())
        }

        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    impl<'a> fmt::MakeWriter<'a> for VecMakeWriter {
        type Writer = VecWriter;

        fn make_writer(&'a self) -> Self::Writer {
            VecWriter(std::sync::Arc::clone(&self.0))
        }
    }

    /// T4-1 & T4-2: Console layer excludes dedicated target routes (e.g. `gateway.access`),
    /// dedicated target route layer emits clean Vector-compatible JSON without `span`/`spans`,
    /// while normal logs on the default layer keep `spans` and `OtelIdsJson`.
    #[test]
    fn t4_1_and_t4_2_console_dedup_and_target_route_json_contract() {
        let routes = vec![
            LogRoute::new("access").include_target("gateway.access"),
            LogRoute::new("error")
                .include_level(Level::ERROR)
                .exclude_target("gateway.access"),
        ];
        let dedicated: Vec<LogRoute> = routes
            .iter()
            .filter(|r| !r.include_targets.is_empty())
            .cloned()
            .collect();

        let console_buf = VecMakeWriter::default();
        let access_buf = VecMakeWriter::default();
        let default_buf = VecMakeWriter::default();

        let console_dedicated = dedicated.clone();
        let access_route = routes[0].clone();
        let default_routes = routes.clone();

        let subscriber = Registry::default()
            .with(
                json_layer(console_buf.clone(), false).with_filter(filter_fn(move |m| {
                    !is_excluded_from_json_console(&console_dedicated, m)
                })),
            )
            .with(
                json_target_route_layer(access_buf.clone(), false)
                    .with_filter(filter_fn(move |m| access_route.matches(m))),
            )
            .with(
                json_layer(default_buf.clone(), false).with_filter(filter_fn(move |m| {
                    !default_routes.iter().any(|r| r.matches(m))
                })),
            );

        tracing::subscriber::with_default(subscriber, || {
            let span = tracing::info_span!("gateway_req", request_id = "req-t4", tenant = "t1");
            let _entered = span.enter();

            let mut event = crate::logging::AccessLogEvent::builder("mazbri-gateway").build();
            event.request_id = std::sync::Arc::from("req-t4");
            event.trace_id = std::sync::Arc::from("0123456789abcdef0123456789abcdef");
            event.span_id = std::sync::Arc::from("0123456789abcdef");
            event.method = "POST".to_string();
            event.path = "/api/v1/gateway".to_string();
            event.status_code = 200;
            event.internal_us = 420;
            crate::logging::emit_access_log("gateway.access", &event);
            tracing::info!(biz = "hello", "normal info log");
            tracing::error!(biz = "boom", "normal error log");
        });

        let console_text = String::from_utf8(
            console_buf
                .0
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .clone(),
        )
        .expect("utf8");
        assert!(
            !console_text.contains("gateway.access"),
            "dedicated access log must not be duplicated to console stdout"
        );
        assert!(console_text.contains("normal info log"));
        assert!(console_text.contains("normal error log"));

        let access_text = take_written_utf8(&access_buf);
        assert_access_route_json(&access_text);

        let default_text = take_written_utf8(&default_buf);
        let default_json: serde_json::Value =
            serde_json::from_str(default_text.trim()).expect("valid default JSON");
        assert!(
            default_json.get("spans").is_some(),
            "normal logs on default layer must retain spans"
        );
    }

    fn take_written_utf8(buf: &VecMakeWriter) -> String {
        String::from_utf8(
            buf.0
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .clone(),
        )
        .expect("utf8")
    }

    fn assert_access_route_json(access_text: &str) {
        let access_json: serde_json::Value =
            serde_json::from_str(access_text.trim()).expect("valid access JSON");
        assert!(access_json.get("timestamp").is_some());
        assert_eq!(
            access_json.get("level").and_then(|v| v.as_str()),
            Some("INFO")
        );
        assert_eq!(
            access_json.get("target").and_then(|v| v.as_str()),
            Some("gateway.access")
        );
        assert!(
            access_json.get("span").is_none() && access_json.get("spans").is_none(),
            "dedicated target route layer must omit redundant span/spans stack"
        );
        let fields = access_json.get("fields").expect("fields");
        assert!(
            fields.is_object(),
            "fields must be an unescaped JSON object without double-serialized message string"
        );
        assert_eq!(
            fields.get("service").and_then(|v| v.as_str()),
            Some("mazbri-gateway")
        );
        assert!(fields.get("host").and_then(|v| v.as_str()).is_some());
        assert_eq!(
            fields.get("message").and_then(|v| v.as_str()),
            Some("request_completed")
        );
        assert_eq!(
            fields.get("response_flags").and_then(|v| v.as_str()),
            Some("-")
        );
        assert_eq!(
            fields.get("trace_id").and_then(|v| v.as_str()),
            Some("0123456789abcdef0123456789abcdef")
        );
        assert_eq!(
            fields.get("span_id").and_then(|v| v.as_str()),
            Some("0123456789abcdef")
        );
        assert_eq!(
            fields.get("request_id").and_then(|v| v.as_str()),
            Some("req-t4")
        );
        assert!(
            fields.get("client_request_id").is_none()
                && fields.get("error_code").is_none()
                && fields.get("cache_hit").is_none()
                && fields.get("post_response_us").is_none(),
            "empty, false, and zero fields must be omitted in compact JSON"
        );
        assert_eq!(
            fields
                .get("internal_us")
                .and_then(serde_json::Value::as_u64),
            Some(420)
        );
    }

    #[test]
    fn direct_access_writer_emits_vector_compatible_json_and_flushes_to_disk() {
        let dir = std::env::temp_dir().join(format!(
            "mazbri-direct-access-test-{}",
            uuid::Uuid::new_v4()
        ));
        fs::create_dir_all(&dir).expect("mkdir");

        let (sender, guard) =
            spawn_direct_access_writer(&dir, "mazbri-gateway-test.access").expect("spawn writer");
        let mut event = crate::logging::AccessLogEvent::builder("mazbri-gateway").build();
        event.request_id = std::sync::Arc::from("req-t4");
        event.trace_id = std::sync::Arc::from("0123456789abcdef0123456789abcdef");
        event.span_id = std::sync::Arc::from("0123456789abcdef");
        event.method = "POST".to_string();
        event.path = "/api/v1/gateway".to_string();
        event.status_code = 200;
        event.internal_us = 420;

        assert!(sender.try_emit("gateway.access", &event));
        sender.flush(Duration::from_secs(2));

        let log_path = dir.join("mazbri-gateway-test.access.log");
        let written = fs::read_to_string(&log_path).expect("read direct access log");
        assert_access_route_json(&written);

        drop(guard);
        assert!(
            !sender.try_emit("gateway.access", &event),
            "disconnected direct writer must report false so caller can fall back cleanly"
        );
        let _ = fs::remove_dir_all(&dir);
    }
}
