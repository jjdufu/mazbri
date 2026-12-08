use crate::manager::CbProExtManager;
use mazbri_rpc::{
    CBProExtService, HealthResponse, ObservationRequest, ObservationResponse,
    RuntimeDecisionRequest, RuntimeDecisionResponse,
};
use std::sync::Arc;
use tarpc::context::Context;
use tracing::info;

#[derive(Clone)]
pub struct CBProExtServiceImpl {
    manager: Arc<CbProExtManager>,
}

impl CBProExtServiceImpl {
    #[must_use]
    pub fn new(manager: Arc<CbProExtManager>) -> Self {
        Self { manager }
    }
}

impl CBProExtService for CBProExtServiceImpl {
    fn record_observation(
        self,
        _context: Context,
        request: ObservationRequest,
    ) -> impl std::future::Future<Output = ObservationResponse> {
        info!(
            event_type = % request.event_type, request_id = % request.request_id,
            tenant_id = % request.tenant_id, product_id = % request.product_id,
            "record_observation called"
        );
        std::future::ready(self.manager.record_observation(&request))
    }

    async fn get_runtime_decision(
        self,
        _context: Context,
        request: RuntimeDecisionRequest,
    ) -> RuntimeDecisionResponse {
        info!(
            tenant_id = % request.tenant_id, product_id = % request.product_id,
            cache_key = % request.cache_key, "get_runtime_decision called"
        );
        self.manager.get_runtime_decision(request).await
    }

    fn health(self, _context: Context) -> impl std::future::Future<Output = HealthResponse> {
        std::future::ready(HealthResponse {
            status: "ok".to_string(),
            service: "cbpro-ext-service".to_string(),
            timestamp: chrono::Utc::now().timestamp(),
        })
    }
}
