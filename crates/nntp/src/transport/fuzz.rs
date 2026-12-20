//! Feed valid application records through the real receive buffer without a socket.
use std::io::Write;

use super::*;

// Complete a fresh in-memory handshake per input. Only the server configuration is shared.
fn session(
    config: Arc<rustls::ServerConfig>,
) -> (UnbufferedClientConnection, rustls::ServerConnection) {
    let mut server = rustls::ServerConnection::new(config).unwrap();
    let mut client = UnbufferedClientConnection::new(
        Arc::new(crate::tls::client_config(false).unwrap()),
        "localhost".try_into().unwrap(),
    )
    .unwrap();
    let mut rx = Vec::new();
    let mut tx = Vec::new();
    for _ in 0..32 {
        let UnbufferedStatus { discard, state } = client.process_tls_records(&mut rx);
        match state.unwrap() {
            ConnectionState::EncodeTlsData(mut enc) => {
                encode_into_tx(&mut tx, |buf| enc.encode(buf)).unwrap()
            }
            ConnectionState::TransmitTlsData(sent) => {
                sent.done();
                let mut bytes = tx.as_slice();
                while !bytes.is_empty() {
                    assert_ne!(server.read_tls(&mut bytes).unwrap(), 0);
                    server.process_new_packets().unwrap();
                }
                tx.clear();
            }
            ConnectionState::BlockedHandshake => {
                assert_ne!(server.write_tls(&mut rx).unwrap(), 0);
            }
            ConnectionState::WriteTraffic(_) => {
                assert!(!server.is_handshaking());
                assert_eq!(discard, rx.len());
                return (client, server);
            }
            _ => panic!("unexpected handshake state"),
        }
        rx.drain(..discard);
    }
    panic!("handshake did not complete");
}

/// Vary network fragmentation independently of where the consumer stops for each reply.
pub fn fuzz_transport(
    config: Arc<rustls::ServerConfig>,
    data: &[u8],
    fragment: usize,
    reply: usize,
) {
    let (client, mut server) = session(config);
    let mut wire = Vec::new();
    for record in data.chunks(16_384) {
        server.writer().write_all(record).unwrap();
        while server.wants_write() {
            assert_ne!(server.write_tls(&mut wire).unwrap(), 0);
        }
    }
    server.send_close_notify();
    while server.wants_write() {
        assert_ne!(server.write_tls(&mut wire).unwrap(), 0);
    }

    let tcp = TrackedTcp {
        inner: TcpState::Empty,
        link: Arc::new(Link::new()),
        wait: None,
        watch: false,
    };
    let usage = Arc::new(Usage::default());
    let mut stream = Metered::with_tcp(tcp, Some(client), Some(Arc::clone(&usage)));
    let mut input = wire.as_slice();
    let mut pos = 0;
    for _ in 0..=wire.len() + data.len() + 1 {
        let outcome = stream
            .drain_buffered(|bytes| {
                let used = bytes.len().min(reply - pos % reply);
                assert_eq!(&bytes[..used], &data[pos..pos + used]);
                pos += used;
                (used, pos % reply == 0)
            })
            .unwrap();
        assert_eq!(stream.consumed, pos as u64);
        match outcome {
            DrainOutcome::Stopped => assert_eq!(pos % reply, 0),
            DrainOutcome::NeedRead => {
                stream.prepare_rx_space().unwrap();
                let n = fragment
                    .min(input.len())
                    .min(stream.rx_buf.len() - stream.rx_end);
                assert_ne!(n, 0);
                stream.rx_buf[stream.rx_end..stream.rx_end + n].copy_from_slice(&input[..n]);
                stream.rx_end += n;
                input = &input[n..];
            }
            DrainOutcome::Eof => {
                assert_eq!(pos, data.len());
                assert!(input.is_empty());
                assert_eq!(usage.used(), data.len() as u64);
                assert_eq!(stream.unpaid, usage.used());
                return;
            }
            DrainOutcome::NeedFlush => panic!("unexpected control traffic"),
        }
    }
    panic!("transport made no progress");
}
