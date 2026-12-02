//! Test support: a loopback NNTP server, a loopback SOCKS5 proxy and a deterministic yEnc
//! corpus.
//!
//! Dev-dependency only. Never link this into the product binary.

mod corpus;
mod server;
mod socks;

pub use corpus::{Article, Corpus, placed, post};
pub use server::{Impairment, LoopbackServer};
pub use socks::{SocksConfig, SocksProxy};
