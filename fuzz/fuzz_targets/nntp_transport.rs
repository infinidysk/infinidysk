#![no_main]

use libfuzzer_sys::fuzz_target;
use std::sync::{Arc, LazyLock};

static SERVER: LazyLock<Arc<rustls::ServerConfig>> = LazyLock::new(|| {
    infinidysk_testkit::self_signed_server_config_for(&[&rustls::version::TLS13]).unwrap()
});

fuzz_target!(|data: &[u8]| {
    let [a, b, c, d, payload @ ..] = data else {
        return;
    };
    let fragment = usize::from(u16::from_le_bytes([*a, *b])).max(1);
    let reply = usize::from(u16::from_le_bytes([*c, *d])).max(1);
    infinidysk_nntp::fuzz_transport(Arc::clone(&SERVER), payload, fragment, reply);
});
