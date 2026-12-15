//! Network primitives (outbound SSRF guards and high-backlog inbound TCP listeners).

pub mod ssrf;

use std::io;
use std::net::SocketAddr;

pub use ssrf::{
    SsrfChecker, SsrfConfig, SsrfError, SsrfSafeResolver, build_internal_http_client,
    build_safe_http_client, encode_path_segment, extract_ssrf_error, is_always_blocked_ip,
    is_blocked_ip, parse_ip_network_entry, safe_http_client_builder,
};

/// Minimum TCP listen backlog passed to `listen(2)` for production services.
///
/// Rust's `std::net::TcpListener::bind` / `tokio::net::TcpListener::bind` hardcodes
/// `backlog = 128`, which overflows into SYN cookies and drops connections under cold-start
/// high-concurrency bursts even when `net.core.somaxconn` is raised.
pub const MIN_TCP_LISTEN_BACKLOG: u32 = 1024;

/// Default upper TCP listen backlog passed to `listen(2)` (clamped by kernel `somaxconn`).
pub const DEFAULT_TCP_LISTEN_BACKLOG: u32 = 8192;

/// Derives an appropriate TCP listen backlog from a service's `max_connections` setting.
#[must_use]
pub fn tcp_listen_backlog(max_connections: u32) -> u32 {
    max_connections.clamp(MIN_TCP_LISTEN_BACKLOG, DEFAULT_TCP_LISTEN_BACKLOG)
}

/// Binds a TCP listener with `SO_REUSEADDR` and an explicit kernel listen `backlog`.
///
/// Linux clamps `backlog` to `/proc/sys/net/core/somaxconn` automatically.
///
/// # Errors
///
/// Returns an I/O error if socket creation, `SO_REUSEADDR`, bind, or `listen` fails.
pub fn bind_tcp_listener(addr: SocketAddr, backlog: u32) -> io::Result<tokio::net::TcpListener> {
    let socket = match addr {
        SocketAddr::V4(_) => tokio::net::TcpSocket::new_v4()?,
        SocketAddr::V6(_) => tokio::net::TcpSocket::new_v6()?,
    };
    socket.set_reuseaddr(true)?;
    socket.bind(addr)?;
    socket.listen(backlog.max(1))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::{IpAddr, Ipv4Addr};

    #[test]
    fn tcp_listen_backlog_clamps_to_safe_bounds() {
        assert_eq!(tcp_listen_backlog(0), MIN_TCP_LISTEN_BACKLOG);
        assert_eq!(tcp_listen_backlog(128), MIN_TCP_LISTEN_BACKLOG);
        assert_eq!(tcp_listen_backlog(2048), 2048);
        assert_eq!(tcp_listen_backlog(4096), 4096);
        assert_eq!(tcp_listen_backlog(10_000), DEFAULT_TCP_LISTEN_BACKLOG);
    }

    #[tokio::test]
    async fn bind_tcp_listener_accepts_connections_with_high_backlog() {
        let addr = SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 0);
        let listener =
            bind_tcp_listener(addr, DEFAULT_TCP_LISTEN_BACKLOG).expect("bind loopback listener");
        let bound = listener.local_addr().expect("local_addr");

        let client = tokio::net::TcpStream::connect(bound)
            .await
            .expect("connect to bound listener");
        let (server, peer) = listener.accept().await.expect("accept connection");
        assert_eq!(peer, client.local_addr().expect("client local_addr"));
        drop(server);
        drop(client);
    }
}
