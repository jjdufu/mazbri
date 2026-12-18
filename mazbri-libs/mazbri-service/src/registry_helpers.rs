use mazbri_core::metrics::health::BoxedConfigCenterCheck;
use mazbri_registry::ConfigCenterRegistry;
use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;

pub(crate) fn make_config_center_check(
    registry: Option<&Arc<ConfigCenterRegistry>>,
) -> Option<BoxedConfigCenterCheck> {
    registry.map(|reg| {
        let cm = reg.connection_manager().clone();
        Arc::new(move || {
            let connected = cm.is_connected();
            Box::pin(async move { connected }) as Pin<Box<dyn Future<Output = bool> + Send>>
        }) as BoxedConfigCenterCheck
    })
}
