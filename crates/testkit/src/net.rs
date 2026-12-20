//! The sockets the test servers listen and dial on: the OS sockets, or turmoil's in a
//! simulation build (`--cfg turmoil`).

#[cfg(not(turmoil))]
pub(crate) use tokio::net::{TcpListener, TcpStream};
#[cfg(turmoil)]
pub(crate) use turmoil::net::{TcpListener, TcpStream};

/// Loopback, or every address of a simulated host: a turmoil listener on loopback is not
/// reachable from another host.
#[cfg(not(turmoil))]
pub(crate) const LISTEN: std::net::Ipv4Addr = std::net::Ipv4Addr::LOCALHOST;
#[cfg(turmoil)]
pub(crate) const LISTEN: std::net::Ipv4Addr = std::net::Ipv4Addr::UNSPECIFIED;
