mod charge;
mod conversion;
mod handlers;
use mazbri_billing::BillingService;
use std::sync::Arc;
#[derive(Clone)]
pub struct BillingTarpcService {
    pub(crate) service_name: Arc<str>,
    pub(crate) billing_service: Arc<BillingService>,
}
impl BillingTarpcService {
    pub fn new(service_name: impl Into<Arc<str>>, billing_service: Arc<BillingService>) -> Self {
        Self {
            service_name: service_name.into(),
            billing_service,
        }
    }
}
