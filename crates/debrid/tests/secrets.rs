//! What leaves the crate in words. It has a process of its own, because the log is captured
//! for the whole process.
#![allow(clippy::unwrap_used)] // Test helpers outside `#[test]` fns; panics are the assertions.
#![allow(clippy::significant_drop_tightening)] // Readers stay open on purpose.

mod common;

use std::fmt::Write as _;
use std::io::Write;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use common::{Rig, bind, config, magnet};
use infinidysk_debrid::{ReadLimits, ReadMode};
use infinidysk_testkit::debrid::{ApiFault, Call, HostFault, Options, Pack, Supply, Target, When};
use tokio::io::AsyncReadExt;

/// Collects what a subscriber prints at the most verbose level.
#[derive(Clone, Default)]
struct Output(Arc<Mutex<Vec<u8>>>);

impl Write for Output {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        self.0.lock().unwrap().extend_from_slice(buf);
        Ok(buf.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

#[tokio::test]
async fn no_token_link_or_magnet_leaves_through_logs_errors_or_debug() {
    let output = Output::default();
    let writer = output.clone();
    let subscriber = tracing_subscriber::fmt()
        .with_env_filter("trace")
        .with_writer(move || writer.clone())
        .finish();
    tracing::subscriber::set_global_default(subscriber).unwrap();

    let mut said = String::new();
    for mut options in [Options::torbox(), Options::real_debrid()] {
        options.host.redirects = 1;
        let rig = Rig::new(options, ReadLimits::BALANCED).await;
        let pack = Pack::season("placeholder-pack", 3, 5_000_000);
        rig.fake.hold(&pack, Supply::Cached);
        let source = magnet(&pack);
        let item = rig.item(&rig.ready(&pack)).await;
        write!(said, "{item:?}{:?}", bind(&item, &pack, 0)).unwrap();
        write!(
            said,
            "{source:?}{:?}{:?}{:?}",
            rig.account,
            rig.accounts,
            config(&rig.fake)
        )
        .unwrap();
        for fault in [
            ApiFault::LostReply,
            ApiFault::NoWork,
            ApiFault::Malformed,
            ApiFault::Status(500),
        ] {
            for call in [Call::Add, Call::Link, Call::Item] {
                rig.fake.fault(call, When::Once, fault.clone());
            }
            write!(said, "{:?}", rig.account.add(&source, true).await).unwrap();
            let file = {
                rig.fake.clear_faults();
                let file = rig.file(&pack, 0).await;
                rig.fake.fault(Call::Link, When::Once, fault);
                file
            };
            for fault in [
                HostFault::Expired,
                HostFault::Drop,
                HostFault::Redirect("https://[::1]:1/placeholder-secret".into()),
                HostFault::Redirect("http://127.0.0.1:1/placeholder-secret".into()),
            ] {
                rig.fake
                    .host()
                    .fault(Target::default(), When::Always, fault);
                let mut reader = rig
                    .account
                    .open(file.clone(), ReadMode::Playback, None)
                    .unwrap();
                write!(said, "{reader:?}").unwrap();
                let read = tokio::time::timeout(Duration::from_millis(100), reader.read_u8()).await;
                write!(said, "{read:?}").unwrap();
                rig.fake.host().clear_faults();
            }
        }
        assert!(rig.fake.host().requests().iter().all(|r| !r.credentials));
        assert_ne!(rig.fake.host().requests(), []);
    }
    let logged = String::from_utf8(output.0.lock().unwrap().clone()).unwrap();
    assert!(
        logged.contains("a hosted request failed"),
        "the log was captured"
    );
    for text in [&logged, &said] {
        for secret in [
            "placeholder-",
            "/dl/",
            "magnet:",
            "token=",
            "Bearer",
            "episode-",
        ] {
            let at = text
                .find(secret)
                .map(|at| &text[at.saturating_sub(200)..at + 40]);
            assert_eq!(at, None, "{secret}");
        }
    }
}
