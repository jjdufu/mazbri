use crate::tarpc_service::CBProExtServiceImpl;
use anyhow::Result;
use mazbri_rpc::CBProExtService;
use mazbri_tls::TlsAcceptor;
use std::net::SocketAddr;
use tracing::info;

/// # Errors
///
/// 底层依赖（数据库、网络、序列化或参数校验）失败时返回错误。
pub async fn serve(
    addr: SocketAddr,
    service: CBProExtServiceImpl,
    tls_acceptor: TlsAcceptor,
    max_connections: u32,
    shutdown_token: mazbri_service::CancellationToken,
) -> Result<()> {
    info!(
        "CBPro-Ext tarpc server listening on {} (mTLS mandatory, max connections: {})",
        addr, max_connections
    );
    mazbri_service::run_tarpc_server!(
        addr,
        service,
        tls_acceptor,
        max_connections,
        shutdown_token,
        |svc: CBProExtServiceImpl, ch| {
            mazbri_core::tarpc_middleware::trace::execute_traced(ch, svc.serve())
        }
    )
    .await
    .map_err(|e| anyhow::anyhow!("tarpc server error: {e}"))?;
    Ok(())
}
