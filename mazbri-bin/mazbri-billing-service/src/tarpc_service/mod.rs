use mazbri_rpc::billing::{BillingService as BillingServiceTrait, HealthResponse};
use sqlx::types::chrono;
use tarpc::context::Context;

#[derive(Clone, Default)]
pub struct BillingTarpcService;

impl BillingTarpcService {
    #[must_use]
    pub const fn new() -> Self {
        Self
    }
}

impl BillingServiceTrait for BillingTarpcService {
    fn health(self, _context: Context) -> impl std::future::Future<Output = HealthResponse> {
        std::future::ready(HealthResponse {
            status: "ok".to_string(),
            service: "billing-service".to_string(),
            timestamp: chrono::Utc::now().timestamp(),
        })
    }
}
