//! Native article probes shared by the one-time importers.

use infinidysk_nntp::{Body, Client, Error};

/// An import learns the posted geometry here, so an article must post its file's size. A
/// clipped slice is never a BODY expectation.
pub(crate) async fn article(client: &Client, id: &str) -> Result<Body, Error> {
    client.migration_body(id).await.and_then(Body::sized)
}

pub(crate) const fn is_provider_error(error: &Error) -> bool {
    !matches!(
        error,
        Error::NotFound
            | Error::Yenc(_)
            | Error::CrcMismatch { .. }
            | Error::TooLarge
            | Error::Placement(_)
            | Error::InvalidArgument(_)
    )
}

#[cfg(test)]
pub(crate) fn loopback_client(server: &infinidysk_testkit::LoopbackServer) -> Client {
    use infinidysk_nntp::{Downloads, Endpoint, Pool, PoolConfig, Provider, TlsMode};
    use std::time::Duration;
    let endpoint = Endpoint::new(
        "127.0.0.1",
        server.addr().port(),
        TlsMode::Plain,
        None,
        Duration::from_secs(5),
    )
    .unwrap();
    let config = PoolConfig {
        max_connections: 2,
        pipeline_depth: 1,
        idle_timeout: Duration::from_secs(5),
        min_connections: 0,
    };
    let pool = Pool::new(endpoint, config, Downloads::new(32)).unwrap();
    Client::new([Provider {
        pool,
        key: String::new(),
        name: "loopback".to_owned(),
        priority: 0,
        backbone: None,
    }])
}

#[cfg(test)]
mod tests {
    use infinidysk_testkit::{LoopbackServer, post};

    use super::*;

    #[tokio::test]
    async fn an_article_without_a_posted_size_gives_no_geometry() {
        let mut articles = post("p", "a.bin", &[7; 100], 100);
        let wire = &mut articles[0].wire;
        let at = wire.windows(9).position(|w| w == b" size=100").unwrap();
        wire.drain(at..at + 9);
        let id = articles[0].message_id.clone();
        let server = LoopbackServer::start(articles).await.unwrap();
        let error = article(&loopback_client(&server), &id).await.unwrap_err();
        assert!(matches!(error, Error::Yenc("missing =ybegin size")));
        assert!(!is_provider_error(&error));
    }
}
