//! 网关阶段 `OTel` Span 辅助：名称即 `stage_name`，保留微秒/纳秒级墙钟耗时与业务诊断属性。

/// 网关阶段 span：名称即 `stage_name`，保留真实墙钟 `Duration`（微秒/纳秒精度）。
#[must_use]
pub struct StageSpan {
    span: mazbri_core::trace_spans::CompletedSpan,
    stage: &'static str,
    failed: bool,
}

pub fn stage_span(stage: &'static str, duration: std::time::Duration) -> StageSpan {
    StageSpan {
        span: mazbri_core::trace_spans::CompletedSpan::new(stage, duration),
        stage,
        failed: false,
    }
}

impl StageSpan {
    pub fn product(mut self, product_id: &str) -> Self {
        self.span = self.span.attr("product_id", product_id.to_string());
        self
    }

    pub fn tenant(mut self, tenant_code: &str) -> Self {
        self.span = self.span.attr("tenant_code", tenant_code.to_string());
        self
    }

    pub fn request_id(mut self, request_id: &str) -> Self {
        if !request_id.is_empty() {
            self.span = self.span.attr("request_id", request_id.to_string());
        }
        self
    }

    pub fn attempt_order(mut self, attempt_order: u32) -> Self {
        if attempt_order > 0 {
            self.span = self.span.attr("attempt_order", i64::from(attempt_order));
        }
        self
    }

    pub fn upstream_mode(mut self, mode: &str) -> Self {
        if !mode.is_empty() {
            self.span = self.span.attr("upstream_mode", mode.to_string());
        }
        self
    }

    pub fn error_code(mut self, code: &str) -> Self {
        if !code.is_empty() {
            self.span = self.span.attr("error_code", code.to_string());
        }
        self
    }

    /// 本阶段出错：span status=error，`error_stage` 属性取阶段名（与访问日志 `error_stage` 一致）。
    pub fn failed(mut self) -> Self {
        self.failed = true;
        self
    }

    /// 以当前 span 为父节点记录。
    pub fn record(self) {
        let parent = mazbri_core::trace_spans::current_context();
        self.record_with_parent(&parent);
    }

    /// 以给定上下文为父节点记录（脱离请求 span 的异步任务用）。
    pub fn record_with_parent(
        self,
        parent: &mazbri_core::trace_spans::OtelContext,
    ) {
        let span = if self.failed {
            self.span
                .attr("error_stage", self.stage)
                .error(format!("{} failed", self.stage))
        } else {
            self.span
        };
        let _ = span.record(parent);
    }
}

/// 将阶段作用域 `tracing::Span` 标记为失败并补写 `error_stage`。
pub fn mark_stage_span_failed(span: &tracing::Span, stage: &'static str) {
    mazbri_core::trace_spans::set_span_attr(span, "error_stage", stage);
    mazbri_core::trace_spans::set_span_error(span, format!("{stage} failed"));
}

/// 将阶段作用域 `tracing::Span` 标记为失败并补写 `error_stage` 与 `error_code`。
pub fn mark_stage_span_failed_with_code(span: &tracing::Span, stage: &'static str, code: &str) {
    if !code.is_empty() {
        mazbri_core::trace_spans::set_span_attr(span, "error_code", code.to_string());
    }
    mark_stage_span_failed(span, stage);
}
