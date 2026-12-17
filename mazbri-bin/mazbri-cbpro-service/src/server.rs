use crate::tarpc_service::CBProServiceImpl;
use anyhow::Result;
use mazbri_rpc::CBProService;
use mazbri_tls::TlsAcceptor;
use std::net::SocketAddr;
use tracing::info;
pub async fn serve(
    addr: SocketAddr,
    service: CBProServiceImpl,
    tls_acceptor: TlsAcceptor,
    max_connections: u32,
    shutdown_token: mazbri_service::CancellationToken,
) -> Result<()> {
    info!(
        "CBPro tarpc server listening on {} (mTLS mandatory, max connections: {})",
        addr, max_connections
    );
    mazbri_service::run_tarpc_server!(
        addr,
        service,
        tls_acceptor,
        max_connections,
        shutdown_token,
        |svc: CBProServiceImpl, ch| {
            mazbri_core::tarpc_middleware::trace::execute_traced(ch, svc.serve())
        }
    )
    .await
    .map_err(|e| anyhow::anyhow!("tarpc server error: {e}"))?;
    Ok(())
}
