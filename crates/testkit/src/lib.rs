//! Test support: a loopback NNTP server, a loopback SOCKS5 proxy, a loopback PostgreSQL
//! login, a deterministic yEnc corpus and, in [`debrid`], simulated debrid services. A
//! simulation build (`--cfg turmoil`) runs the servers on turmoil's network and adds the
//! shared simulation helpers in `sim`.
//!
//! Dev-dependency only. Never link this into the product binary.

mod corpus;
pub mod debrid;
mod net;
mod postgres;
mod server;
#[cfg(turmoil)]
pub mod sim;
mod socks;

pub use corpus::{Article, Corpus, placed, post};
pub use postgres::{FakePostgres, Login};
pub use server::{
    Impairment, LoopbackServer, QuitReply, Refusal, self_signed_config,
    self_signed_server_config_for,
};
pub use socks::{SocksConfig, SocksProxy};
