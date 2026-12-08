pub use crate::common::HealthResponse;

#[tarpc::service]
pub trait BillingService {
    async fn health() -> HealthResponse;
}

#[cfg(test)]
mod tests {
    use super::BillingServiceRequest;

    #[test]
    fn billing_tarpc_service_does_not_expose_add_funds() {
        let err = serde_json::from_value::<BillingServiceRequest>(serde_json::json!({
            "AddFunds": {
                "request": {
                    "tenant_id": "fc391546-7925-4139-b06e-6cfe9f3c8a70",
                    "amount": { "value": 100, "currency": "CNY", "decimals": 6 }
                }
            }
        }));
        assert!(
            err.is_err(),
            "AddFunds must not be part of BillingServiceRequest tarpc enum"
        );
    }
}
