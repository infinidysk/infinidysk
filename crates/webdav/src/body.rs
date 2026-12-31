//! Bound publication waits to the HTTP chunks still owned by the transport.

use std::io;

use bytes::Bytes;
use infinidysk_vfs::{Handle, ReadFence, ReadLease};

struct Chunk {
    data: Bytes,
    _lease: ReadLease,
}

impl AsRef<[u8]> for Chunk {
    fn as_ref(&self) -> &[u8] {
        &self.data
    }
}

pub(crate) async fn chunk(
    reader: &mut Handle,
    remaining: &mut u64,
    fence: Option<&ReadFence>,
) -> io::Result<Option<Bytes>> {
    if *remaining == 0 {
        return Ok(None);
    }
    let lease = match fence {
        Some(fence) => Some(fence.read().await?),
        None => None,
    };
    let want = usize::try_from(*remaining).map_or(super::CHUNK, |left| left.min(super::CHUNK));
    let Some(data) = reader.read_chunk(want).await? else {
        return Ok(None);
    };
    *remaining -= data.len() as u64;
    Ok(Some(match lease {
        Some(lease) => Bytes::from_owner(Chunk {
            data,
            _lease: lease,
        }),
        None => data,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use infinidysk_core::ItemId;
    use infinidysk_db::Db;
    use infinidysk_nntp::Client;
    use infinidysk_stream::Budget;
    use infinidysk_vfs::{Delivery, Node, Origin, Vfs};
    use std::sync::Arc;
    use std::time::Duration;

    #[tokio::test]
    #[allow(clippy::significant_drop_tightening)] // The reader ends with the function.
    async fn chunk_slices_hold_admission_but_the_http_stream_does_not() {
        let db = Db::connect("sqlite::memory:").await.unwrap();
        let item = db.item(ItemId::CONTENT).await.unwrap().unwrap();
        let vfs = Vfs::new(db, Arc::new(Client::new([])), Budget::new(1), 0, "/mnt");
        let fence = vfs.read_fence(ItemId::new());
        let len = 2 * super::super::CHUNK;
        let node = Node::Link {
            item,
            target: "a".repeat(len),
        };
        let origin = Origin {
            delivery: Delivery::WebDav,
            client: "test".into(),
            player: None,
        };
        let mut reader = vfs.open(&node, origin).await.unwrap().unwrap();
        let mut remaining = len as u64;
        let data = chunk(&mut reader, &mut remaining, Some(&fence))
            .await
            .unwrap()
            .unwrap();
        let slice = data.slice(1..3);
        drop(data);
        assert!(
            tokio::time::timeout(Duration::from_millis(20), fence.write())
                .await
                .is_err()
        );
        drop(slice);
        let mut publication = fence.write().await;
        publication
            .retire()
            .unwrap()
            .acknowledge_after(async { Ok(()) })
            .await
            .unwrap();
        drop(publication);
        assert!(
            chunk(&mut reader, &mut remaining, Some(&fence))
                .await
                .unwrap()
                .is_some()
        );
        assert!(
            chunk(&mut reader, &mut remaining, Some(&fence))
                .await
                .unwrap()
                .is_none()
        );
        assert_eq!(remaining, 0);
        drop(fence.write().await);
    }
}
