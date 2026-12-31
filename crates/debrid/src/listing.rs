//! Reading an account's list in pages while it may change.

use futures_util::future::BoxFuture;

use crate::error::Error;
use crate::remote::Remote;

/// An entry of an account's list.
pub(crate) struct Listed {
    pub(crate) id: String,
    /// `None` for an entry that names no v1 torrent.
    pub(crate) remote: Option<Remote>,
}

/// Some entries of a list, and the length of the whole list if the service tells.
pub(crate) type Entries = (Vec<Listed>, Option<u64>);

/// Reads a list to its end through `page`, which returns entries from an offset on, up to a
/// limit. Each page starts with the last entry of the one before, so an entry that moves
/// away in between is noticed. New ones come first, so the first entry is looked at again.
pub(crate) async fn whole<'a>(
    limit: u64,
    page: impl Fn(u64, u64) -> BoxFuture<'a, Result<Entries, Error>>,
) -> Result<Vec<Listed>, Error> {
    const TRIES: usize = 3;
    // No account comes near this, so a list that goes on is broken.
    const MOST: usize = 100_000;
    'again: for _ in 0..TRIES {
        let mut all: Vec<Listed> = Vec::new();
        loop {
            let offset = all.len().saturating_sub(1) as u64;
            let (mut entries, total) = page(offset, limit).await?;
            let end = is_last(offset, entries.len(), limit, total);
            if let Some(last) = all.pop()
                && entries.first().is_none_or(|first| first.id != last.id)
            {
                continue 'again;
            }
            all.append(&mut entries);
            if all.len() > MOST {
                return Err(Error::Malformed("a list without an end"));
            }
            if end {
                if offset > 0 {
                    let (now, _) = page(0, 1).await?;
                    if now.first().map(|e| &e.id) != all.first().map(|e| &e.id) {
                        continue 'again;
                    }
                }
                return Ok(all);
            }
        }
    }
    Err(Error::unavailable(
        "the account's list kept changing while it was read",
    ))
}

/// Whether a page of `entries` out of `limit` at `offset` reaches the end of the list.
pub(crate) fn is_last(offset: u64, entries: usize, limit: u64, total: Option<u64>) -> bool {
    let entries = entries as u64;
    // A page with nothing new ends the list, whatever the service says.
    entries <= 1 || total.map_or(entries < limit, |total| offset + entries >= total)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex;

    fn entries(ids: &[u64]) -> Vec<Listed> {
        let entry = |id: &u64| Listed {
            id: id.to_string(),
            remote: None,
        };
        ids.iter().map(entry).collect()
    }

    /// Serves `ids` in pages of 3 and lets `change` edit them before each page.
    async fn read(
        ids: Vec<u64>,
        total: bool,
        change: impl Fn(usize, &mut Vec<u64>),
    ) -> Result<Vec<String>, Error> {
        let state = Mutex::new((0, ids));
        let all = whole(3, |offset, limit| {
            let mut state = state.lock().unwrap();
            state.0 += 1;
            let pages = state.0;
            change(pages, &mut state.1);
            let from = usize::try_from(offset).unwrap().min(state.1.len());
            let to = (from + usize::try_from(limit).unwrap()).min(state.1.len());
            let len = state.1.len() as u64;
            let page = (entries(&state.1[from..to]), total.then_some(len));
            drop(state);
            Box::pin(async { Ok(page) })
        })
        .await?;
        Ok(all.into_iter().map(|l| l.id).collect())
    }

    #[tokio::test]
    async fn a_list_is_read_once_and_whole() {
        for len in 0..12 {
            for total in [false, true] {
                let ids: Vec<u64> = (0..len).collect();
                let want: Vec<String> = ids.iter().map(u64::to_string).collect();
                assert_eq!(read(ids, total, |_, _| {}).await.unwrap(), want);
            }
        }
    }

    #[tokio::test]
    async fn an_entry_that_leaves_between_pages_hides_no_other() {
        let ids: Vec<u64> = (0..8).collect();
        let gone = |page: usize, ids: &mut Vec<u64>| {
            if page == 2 {
                ids.remove(0);
            }
        };
        let read_all = read(ids.clone(), false, gone).await.unwrap();
        assert_eq!(read_all, ["1", "2", "3", "4", "5", "6", "7"]);

        // One that comes in front after the first page is noticed too.
        let new = |page: usize, ids: &mut Vec<u64>| {
            if page == 4 {
                ids.insert(0, 100);
            }
        };
        let read_all = read(ids.clone(), false, new).await.unwrap();
        assert_eq!(read_all.first().map(String::as_str), Some("100"));
        assert_eq!(read_all.len(), 9);

        let restless = |_: usize, ids: &mut Vec<u64>| {
            ids.insert(0, 100 + ids.len() as u64);
        };
        let error = read(ids, false, restless).await.unwrap_err();
        assert!(matches!(error, Error::Unavailable(_)));
    }
}
