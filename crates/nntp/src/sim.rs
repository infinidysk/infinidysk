//! What a simulation build (`--cfg turmoil`) replaces: the TCP socket, and the clock that
//! the circuit breaker, the pool's dial pauses and a connection's read budgets count from.
//! Every other build gets the OS socket and `std`'s clock.
//!
//! ponytail: the missing-article cache's TTL, the client's statistics and the trace stamps
//! still read real time in a simulation. A scenario that needs one of them moves its clock
//! to the [`Instant`] here.

#[cfg(not(turmoil))]
pub(crate) use {std::time::Instant, tokio::net::TcpStream};
#[cfg(turmoil)]
pub(crate) use {tokio::time::Instant, turmoil::net::TcpStream};

/// An [`Instant`] as a Tokio timer deadline.
#[cfg(not(turmoil))]
pub(crate) fn deadline(at: Instant) -> tokio::time::Instant {
    at.into()
}
#[cfg(turmoil)]
pub(crate) const fn deadline(at: Instant) -> tokio::time::Instant {
    at
}

/// A socket off its runtime, on the way to another I/O shard. A simulated socket stays
/// on its host, and no simulation runs an I/O runtime, so there it is the socket itself.
#[cfg(not(turmoil))]
pub(crate) type Detached = std::net::TcpStream;
#[cfg(turmoil)]
pub(crate) type Detached = TcpStream;

#[cfg(not(turmoil))]
pub(crate) fn detach(tcp: TcpStream) -> std::io::Result<Detached> {
    tcp.into_std()
}
#[cfg(turmoil)]
#[allow(clippy::unnecessary_wraps)] // the signature of the build that converts the socket
pub(crate) const fn detach(tcp: TcpStream) -> std::io::Result<Detached> {
    Ok(tcp)
}

#[cfg(not(turmoil))]
pub(crate) fn attach(tcp: Detached) -> std::io::Result<TcpStream> {
    tcp.set_nonblocking(true)?;
    TcpStream::from_std(tcp)
}
#[cfg(turmoil)]
#[allow(clippy::unnecessary_wraps)] // the signature of the build that converts the socket
pub(crate) const fn attach(tcp: Detached) -> std::io::Result<TcpStream> {
    Ok(tcp)
}
