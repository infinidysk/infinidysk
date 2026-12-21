use std::collections::HashSet;
use std::ops::Range;

use infinidysk_nntp::{Body, Client, Error as ReadError, Expect, MAX_DECODED_LEN};

use super::{Article, Budget, Damage, Error};
use crate::nzb;

#[derive(Clone)]
struct Slot {
    id: Option<String>,
    /// Only this provider's numbered copy is proven to occupy this slot.
    numbered_provider: Option<u16>,
    range: Option<Range<u64>>,
    damage: Option<Damage>,
}

#[derive(Default)]
pub(super) struct Slots {
    parts: Vec<Slot>,
    length: Option<u64>,
    total: Option<usize>,
    ledger: Ledger,
}

pub(super) const ADJACENT: &str = "adjacent unavailable articles have ambiguous boundaries; trusted stored byte ranges are needed";

/// Proven damage over the slots read so far, walked in file order.
#[derive(Default)]
struct Ledger {
    /// Next slot to examine.
    next: usize,
    /// End of the last exact range.
    end: u64,
    /// A read slot without a range, waiting for the next exact start.
    open: Option<usize>,
    missing: SliceCount,
    /// Two neighbouring slots have no range, so `finish` cannot place them.
    ambiguous: bool,
    /// The ranges do not chain; the ledger stops and `finish` reports why.
    stopped: bool,
}

/// Distinct PAR2 slices touched by ascending byte ranges.
#[derive(Default)]
struct SliceCount {
    last: Option<u64>,
    count: usize,
}

impl SliceCount {
    fn add(&mut self, range: &Range<u64>, size: u64) {
        if range.is_empty() || size == 0 {
            return;
        }
        let first = (range.start / size).max(self.last.map_or(0, |last| last + 1));
        let last = (range.end - 1) / size;
        if first <= last {
            self.count = self
                .count
                .saturating_add(usize::try_from(last - first + 1).unwrap_or(usize::MAX));
            self.last = Some(last);
        }
    }
}

/// Distinct slices of a layout that overlap an article every provider answered as missing.
pub(super) fn missing_slices(articles: &[Article], size: u64) -> usize {
    let mut slices = SliceCount::default();
    for article in articles {
        if article.id.is_some() && article.damage == Some(Damage::Missing) {
            slices.add(&article.range, size);
        }
    }
    slices.count
}

/// One article's exact range at `offset`, as `finish` requires.
fn contiguous(range: &Range<u64>, offset: u64, length: u64) -> bool {
    range.start == offset
        && range.end > offset
        && range.end <= length
        && range.end - offset <= MAX_DECODED_LEN as u64
}

impl Slots {
    pub fn expect(&self, index: usize) -> Option<Expect> {
        let range = self.parts[index].range.as_ref()?;
        Some(Expect::exact(
            range.start,
            u32::try_from(range.end - range.start).ok()?,
        ))
    }

    /// A surplus listing can hide a gap. Validate every posted part and range
    /// before replaying the source in byte order for identity and slice checks.
    pub async fn placed(
        client: &Client,
        file: &nzb::File,
        sources: &[infinidysk_par2::File],
        size: usize,
        budget: &mut Budget,
    ) -> Result<Self, Error> {
        use sha2::{Digest as _, Sha256};

        let mut slots = Self::default();
        let count = file.segments.len();
        // Digest table, surplus entries and one set of probed IDs. Drop the
        // digest table before probing. Slot and message-ID storage is separate.
        let scratch = count
            .checked_mul(160)
            .ok_or(Error::Limit("placement metadata"))?;
        budget.metadata(scratch)?;
        let mut hashes = std::collections::HashMap::with_capacity(count);
        let mut extra = Vec::with_capacity(count);
        let (width, reserved) = budget.admit_reads(client, MAX_DECODED_LEN)?;
        for chunk in file.segments.chunks(width) {
            let ids = chunk
                .iter()
                .map(|s| (s.id.as_str(), None))
                .collect::<Vec<_>>();
            for (entry, result) in chunk.iter().zip(budget.bodies(client, &ids).await?) {
                let body =
                    match super::survivor(client, &entry.id, None, result, sources, size, budget)
                        .await
                    {
                        Ok(body) => body,
                        Err(Error::Source(
                            ReadError::NotFound
                            | ReadError::CrcMismatch { .. }
                            | ReadError::Yenc(_)
                            | ReadError::TooLarge,
                        )) => {
                            return Err(Error::Unavailable(
                                "cannot place an unreadable article in a reordered listing",
                            ));
                        }
                        Err(error) => return Err(error),
                    };
                let number = body
                    .part
                    .filter(|&p| p != 0)
                    .ok_or(Error::Unavailable("missing yEnc part number"))?;
                let index = (number - 1) as usize;
                if slots.total.is_some_and(|total| index >= total)
                    || body.total.is_some_and(|total| number > total)
                {
                    return Err(Error::Unavailable("yEnc total part counts disagree"));
                }
                slots.grow(index + 1, budget)?;
                if slots
                    .expect(index)
                    .is_some_and(|expected| !expected.admits_body(&body))
                {
                    return Err(Error::Unavailable(
                        "copies of a posted part have different ranges",
                    ));
                }
                slots.observe(index, &body, budget)?;
                let mut provider = body.provider.filter(|_| body.inferred.is_some());
                let slot = &mut slots.parts[index];
                let hash = Sha256::digest(&body.data);
                if let Some(previous) = hashes.insert(index, hash) {
                    if previous != hash {
                        return Err(Error::Unavailable("copies of a posted part disagree"));
                    }
                    // Prefer the correctly numbered copy. Keep both identities
                    // until any missing offset has been tried on other providers.
                    budget.metadata(entry.id.len())?;
                    let mut spare = entry.id.clone();
                    if entry.number == i64::from(number)
                        && let Some(id) = &mut slot.id
                    {
                        std::mem::swap(id, &mut spare);
                        std::mem::swap(&mut slot.numbered_provider, &mut provider);
                    }
                    extra.push((index, spare, provider));
                } else {
                    budget.metadata(entry.id.len())?;
                    slot.id = Some(entry.id.clone());
                    slot.numbered_provider = provider;
                }
            }
        }
        drop(hashes);
        if extra.is_empty() && slots.parts.iter().any(|slot| slot.id.is_none()) {
            return Err(Error::Unavailable("NZB and yEnc part numbers disagree"));
        }
        // Providers can hold different parts under one ID. Probe only the
        // surplus entries, once per ID for each exactly bounded gap.
        let source = super::unique_source(sources, slots.length);
        for index in 0..slots.len() {
            if slots.id(index).is_some() {
                continue;
            }
            let range = slots.gap(
                index,
                slots
                    .length
                    .ok_or(Error::Unavailable("unknown source length"))?,
            )?;
            let expect = Expect::exact(
                range.start,
                u32::try_from(range.end - range.start).map_err(|_| Error::Limit("article"))?,
            );
            let expect = source
                .and_then(|i| expect.source(&sources[i], size))
                .unwrap_or(expect);
            let mut asked = HashSet::new();
            let mut found = None;
            let mut unresolved = None;
            'copies: for (i, (occupied, spare, provider)) in extra.iter().enumerate() {
                let slot = &slots.parts[*occupied];
                for (id, except) in [
                    (Some(spare.as_str()), *provider),
                    (slot.id.as_deref(), slot.numbered_provider),
                ] {
                    let Some(id) = id else { continue };
                    budget.comparison()?;
                    if !asked.insert(id) {
                        continue;
                    }
                    let copy = if let Some(known) = except {
                        budget
                            .provider(client, id, Some(expect), false, &[known])
                            .await
                    } else {
                        budget.body_at(client, id, Some(expect)).await
                    };
                    match copy {
                        Ok(body) => {
                            found = Some((i, id != spare, body));
                            break 'copies;
                        }
                        Err(Error::Source(ReadError::Placement(p))) if !p.agree => {
                            return Err(Error::Unavailable(
                                "provider copies disagree on placement",
                            ));
                        }
                        Err(Error::Source(ReadError::Placement(_) | ReadError::NotFound)) => {}
                        // Another ID may fill the gap even if this ID has a
                        // numbered copy we cannot place here. Never count
                        // an unresolved search as proof of an omission.
                        Err(error @ Error::Unavailable(_)) => unresolved = Some(error),
                        Err(error) => return Err(error),
                    }
                }
            }
            if let Some((i, swap, body)) = found {
                let (occupied, mut spare, provider) = extra.swap_remove(i);
                let slot = &mut slots.parts[occupied];
                if swap && let Some(id) = &mut slot.id {
                    std::mem::swap(id, &mut spare);
                    slot.numbered_provider = provider;
                }
                slots.observe(index, &body, budget)?;
                slots.parts[index].id = Some(spare);
            } else if let Some(error) = unresolved {
                return Err(error);
            }
        }
        for (_, id, _) in extra {
            budget.refund(id.len());
        }
        budget.refund(reserved + scratch);
        Ok(slots)
    }

    fn gap(&self, i: usize, length: u64) -> Result<Range<u64>, Error> {
        let start = if i == 0 {
            0
        } else {
            self.parts[i - 1]
                .range
                .as_ref()
                .ok_or(Error::Unavailable(ADJACENT))?
                .end
        };
        let end = if let Some(next) = self.parts.get(i + 1) {
            next.range
                .as_ref()
                .ok_or(Error::Unavailable(ADJACENT))?
                .start
        } else if self.total == Some(self.parts.len()) {
            length
        } else {
            return Err(Error::Unavailable(
                "an unavailable last article has no known end; a yEnc part count or trusted stored byte ranges are needed",
            ));
        };
        if !contiguous(&(start..end), start, length) {
            return Err(Error::Unavailable("invalid omitted article range"));
        }
        Ok(start..end)
    }

    pub fn new(file: &nzb::File, budget: &mut Budget) -> Result<Self, Error> {
        let mut slots = Self::default();
        let count = file.segments.iter().try_fold(0, |count, segment| {
            let number = usize::try_from(segment.number)
                .ok()
                .filter(|&n| n > 0)
                .ok_or(Error::Unavailable(
                    "NZB part numbers cannot place unavailable articles",
                ))?;
            Ok::<_, Error>(count.max(number))
        })?;
        slots.grow(count, budget)?;
        for segment in &file.segments {
            let number = usize::try_from(segment.number)
                .ok()
                .filter(|&n| n > 0)
                .ok_or(Error::Unavailable(
                    "NZB part numbers cannot place unavailable articles",
                ))?;
            budget.metadata(segment.id.len())?;
            if slots.parts[number - 1]
                .id
                .replace(segment.id.clone())
                .is_some()
            {
                return Err(Error::Ambiguous("duplicate NZB part number"));
            }
        }
        Ok(slots)
    }

    pub(super) fn grow(&mut self, length: usize, budget: &mut Budget) -> Result<(), Error> {
        if length <= self.parts.len() {
            return Ok(());
        }
        let additional = length - self.parts.len();
        // Includes the simultaneous output Article array during finalization.
        budget.metadata(
            additional
                .checked_mul(size_of::<Slot>() + size_of::<Article>())
                .ok_or(Error::Limit("metadata"))?,
        )?;
        self.parts
            .try_reserve_exact(additional)
            .map_err(|_| Error::Allocation)?;
        self.parts.resize(
            length,
            Slot {
                id: None,
                numbered_provider: None,
                range: None,
                damage: Some(Damage::Omitted),
            },
        );
        Ok(())
    }

    pub fn len(&self) -> usize {
        self.parts.len()
    }
    pub fn id(&self, index: usize) -> Option<&str> {
        self.parts.get(index).and_then(|slot| slot.id.as_deref())
    }
    pub fn damage(&mut self, index: usize, damage: Damage) {
        self.parts[index].damage = Some(damage);
    }

    /// The file length every observed yEnc header agreed on.
    pub const fn length(&self) -> Option<u64> {
        self.length
    }

    /// Distinct slices of `size` bytes that the ledger proved damaged.
    pub const fn missing_slices(&self) -> usize {
        self.ledger.missing.count
    }

    /// Whether two neighbouring read slots have no range, so `finish` must fail.
    pub const fn ambiguous(&self) -> bool {
        self.ledger.ambiguous
    }

    /// Walks the slots read before `upto` in order. Counts the slices of an article
    /// only when every provider answered it as missing and its range is exact:
    /// stored, or bounded by its neighbours. Omitted parts and corrupt bodies are
    /// left to the slice pass, which can still find a saved repair or a good copy.
    pub fn advance(&mut self, upto: usize, size: u64) {
        let length = self.length.unwrap_or(u64::MAX);
        let ledger = &mut self.ledger;
        let lost = |slot: &Slot| slot.id.is_some() && slot.damage == Some(Damage::Missing);
        while !ledger.stopped && !ledger.ambiguous && ledger.next < upto.min(self.parts.len()) {
            let slot = &self.parts[ledger.next];
            if let Some(range) = &slot.range {
                if let Some(open) = ledger.open.take() {
                    let gap = ledger.end..range.start;
                    if !contiguous(&gap, ledger.end, length) {
                        ledger.stopped = true;
                        break;
                    }
                    if lost(&self.parts[open]) {
                        ledger.missing.add(&gap, size);
                    }
                    ledger.end = gap.end;
                }
                if !contiguous(range, ledger.end, length) {
                    ledger.stopped = true;
                    break;
                }
                if lost(slot) {
                    ledger.missing.add(range, size);
                }
                ledger.end = range.end;
            } else if ledger.open.replace(ledger.next).is_some() {
                ledger.ambiguous = true;
            }
            ledger.next += 1;
        }
    }

    pub(super) fn remember(&mut self, index: usize, range: Range<u64>) -> Result<(), Error> {
        let slot = &mut self.parts[index];
        if slot.range.as_ref().is_some_and(|old| *old != range) {
            return Err(Error::Changed("stored article ranges conflict"));
        }
        slot.range = Some(range);
        Ok(())
    }

    pub fn observe(&mut self, index: usize, body: &Body, budget: &mut Budget) -> Result<(), Error> {
        if self.length.is_some_and(|length| length != body.file_size) {
            return Err(Error::Unavailable("yEnc file lengths disagree"));
        }
        let number =
            u32::try_from(index + 1).map_err(|_| Error::Unavailable("yEnc part number"))?;
        if body.part != Some(number)
            && !(body.part.is_none() && self.parts.len() == 1 && index == 0)
        {
            return Err(Error::Unavailable("NZB and yEnc part numbers disagree"));
        }
        if let Some(total) = body.total {
            let total = usize::try_from(total).map_err(|_| Error::Limit("part count"))?;
            if total < self.parts.len() || self.total.is_some_and(|previous| previous != total) {
                return Err(Error::Unavailable("yEnc total part counts disagree"));
            }
            self.total = Some(total);
            self.grow(total, budget)?;
        }
        let end = body
            .offset
            .checked_add(body.data.len() as u64)
            .filter(|&end| end <= body.file_size)
            .ok_or(Error::Unavailable(
                "yEnc article is outside the protected file",
            ))?;
        if self.parts[index]
            .range
            .as_ref()
            .is_some_and(|range| *range != (body.offset..end))
        {
            return Err(Error::Changed(
                "stored article range disagrees with yEnc headers",
            ));
        }
        if body.data.is_empty() {
            return Err(Error::Unavailable("empty source article"));
        }
        self.length = Some(body.file_size);
        self.parts[index].range = Some(body.offset..end);
        self.parts[index].damage = None;
        Ok(())
    }

    pub fn finish(self, length: u64) -> Result<Vec<Article>, Error> {
        if self.length.is_some_and(|observed| observed != length) {
            return Err(Error::Changed(
                "observed file length disagrees with the selected source",
            ));
        }
        let mut articles = Vec::new();
        articles
            .try_reserve_exact(self.parts.len())
            .map_err(|_| Error::Allocation)?;
        let mut offset = 0;
        for (i, slot) in self.parts.iter().enumerate() {
            let range = if let Some(range) = &slot.range {
                range.clone()
            } else {
                self.gap(i, length)?
            };
            if !contiguous(&range, offset, length) {
                return Err(Error::Unavailable(
                    "article ranges do not provide exact contiguous source coverage",
                ));
            }
            offset = range.end;
            articles.push(Article {
                id: None,
                range,
                damage: slot.damage,
            });
        }
        if offset != length {
            return Err(Error::Unavailable(
                "source ranges do not cover the whole file",
            ));
        }
        for (article, slot) in articles.iter_mut().zip(self.parts) {
            article.id = slot.id;
        }
        Ok(articles)
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeSet;

    use infinidysk_nntp::Body;
    use tokio_util::sync::CancellationToken;

    use super::super::{Budget, Damage, Error, Limits, Progress};
    use super::Slots;
    use crate::nzb;

    fn budget() -> Budget {
        Budget {
            limits: Limits {
                requests: 10,
                decoded_bytes: 10_000_000,
                memory_bytes: 10_000_000,
                comparisons: 100,
                retained_bytes: 0,
            },
            scratch: 0,
            cancel: CancellationToken::new(),
            network_bytes: 0,
            source: None,
            candidates: None,
            probe: None,
            progress: None,
            run: None,
            legacy_ids: BTreeSet::new(),
            legacy_bytes: 0,
        }
    }

    fn file(parts: i64) -> nzb::File {
        nzb::File {
            subject: String::new(),
            date: None,
            segments: (1..=parts)
                .map(|number| nzb::Segment {
                    id: format!("{number}@test"),
                    bytes: 10,
                    number,
                })
                .collect(),
            gap: false,
        }
    }

    fn body(part: u32, total: Option<u32>, file_size: u64) -> Body {
        Body {
            provider: None,
            inferred: None,
            announced: 10,
            data: vec![0; 10].into(),
            offset: u64::from(part - 1) * 10,
            file_size,
            part: Some(part),
            total,
        }
    }

    #[test]
    fn an_unavailable_last_article_ends_at_eof_only_with_a_known_part_count() {
        let mut budget = budget();
        let mut slots = Slots::new(&file(2), &mut budget).unwrap();
        slots.observe(0, &body(1, None, 20), &mut budget).unwrap();
        slots.damage(1, Damage::Missing);
        assert!(matches!(slots.finish(20), Err(Error::Unavailable(_))));

        let mut slots = Slots::new(&file(2), &mut budget).unwrap();
        slots
            .observe(0, &body(1, Some(2), 20), &mut budget)
            .unwrap();
        slots.damage(1, Damage::Missing);
        let articles = slots.finish(20).unwrap();
        assert_eq!(articles[1].range, 10..20);
    }

    #[test]
    fn the_ledger_counts_each_slice_a_missing_range_touches_once() {
        let mut budget = budget();
        let mut slots = Slots::new(&file(10), &mut budget).unwrap();
        for i in [0, 2, 4, 6, 8, 9] {
            let part = u32::try_from(i + 1).unwrap();
            slots
                .observe(i, &body(part, Some(10), 100), &mut budget)
                .unwrap();
        }
        for i in [1, 3, 5] {
            slots.damage(i, Damage::Missing);
        }
        // Only the slice pass judges a corrupt body: another read may still match.
        slots.damage(7, Damage::Corrupt);
        // With 15-byte slices, 10..20 touches slices 0 and 1, 30..40 slice 2, 50..60 slice 3.
        slots.advance(4, 15);
        assert_eq!(slots.missing_slices(), 2, "30..40 waits for its end");
        slots.advance(10, 15);
        assert_eq!(slots.missing_slices(), 4);
        assert!(!slots.ambiguous());

        let mut slots = Slots::new(&file(4), &mut budget).unwrap();
        slots
            .observe(0, &body(1, Some(4), 40), &mut budget)
            .unwrap();
        slots.damage(1, Damage::Missing);
        slots.damage(2, Damage::Missing);
        slots.advance(3, 15);
        assert!(slots.ambiguous());
        assert_eq!(slots.missing_slices(), 0);
        assert!(matches!(
            slots.finish(40),
            Err(Error::Unavailable(super::ADJACENT))
        ));
    }

    #[test]
    fn an_unavailable_interior_article_spans_its_known_neighbours() {
        let mut budget = budget();
        let mut slots = Slots::new(&file(3), &mut budget).unwrap();
        slots.observe(0, &body(1, None, 30), &mut budget).unwrap();
        slots.observe(2, &body(3, None, 30), &mut budget).unwrap();
        slots.damage(1, Damage::Missing);
        let articles = slots.finish(30).unwrap();
        assert_eq!(articles[1].range, 10..20);
    }

    #[tokio::test]
    async fn a_repair_storage_outage_survives_a_provider_miss_in_single_and_batched_reads() {
        use infinidysk_nntp::{
            Client, Downloads, Endpoint, Error as ReadError, MAX_DECODED_LEN, Pool, PoolConfig,
            Provider, RepairKey, TlsMode,
        };
        use infinidysk_testkit::{LoopbackServer, post};
        let data = b"posted article";
        let articles = post("outage", "f.bin", data, data.len());
        let id = articles[0].message_id.clone();
        let server = LoopbackServer::start(articles).await.unwrap();
        let endpoint = Endpoint::new(
            "127.0.0.1",
            server.addr().port(),
            TlsMode::Plain,
            None,
            std::time::Duration::from_secs(5),
        )
        .unwrap();
        let config = PoolConfig {
            max_connections: 1,
            pipeline_depth: 1,
            idle_timeout: std::time::Duration::from_secs(5),
            min_connections: 0,
        };
        let client = Client::new([Provider {
            pool: Pool::new(endpoint, config, Downloads::new(4)).unwrap(),
            key: "test".to_owned(),
            name: String::new(),
            priority: 0,
            backbone: None,
        }]);
        client.set_repairs(Box::new(|key| match key {
            RepairKey::Article(id) if id != "unrelated@test" => {
                Some(Box::pin(async { Err(ReadError::RepairUnavailable) }))
            }
            _ => None,
        }));
        let progress = std::sync::Arc::new(Progress::default());
        let mut budget = budget();
        budget.progress = Some(std::sync::Arc::clone(&progress));
        budget.limits.decoded_bytes = 8 * MAX_DECODED_LEN as u64;
        // A provider copy still serves the article.
        let body = budget.body(&client, &id).await.unwrap();
        assert_eq!(body.data.as_ref(), data);
        assert!(matches!(
            budget.body(&client, "missing@test").await,
            Err(Error::Source(ReadError::RepairUnavailable))
        ));
        let batch = budget
            .bodies(
                &client,
                &[id.as_str(), "missing-batch@test", "unrelated@test"].map(|id| (id, None)),
            )
            .await
            .unwrap();
        assert!(matches!(
            batch.as_slice(),
            [
                Ok(_),
                Err(Error::Source(ReadError::RepairUnavailable)),
                Err(Error::Source(ReadError::NotFound)),
            ]
        ));
        // Only the article with no repair counts as a provider miss.
        assert_eq!(progress.requests(), (5, 1));
    }

    #[tokio::test]
    async fn a_damaged_local_repair_falls_back_to_providers() {
        use infinidysk_nntp::{
            Client, Downloads, Endpoint, MAX_DECODED_LEN, Pool, PoolConfig, Provider, RepairKey,
            TlsMode,
        };
        use infinidysk_testkit::{LoopbackServer, post};
        let data = b"posted article";
        let articles = post("fallback", "f.bin", data, data.len());
        let id = articles[0].message_id.clone();
        let server = LoopbackServer::start(articles).await.unwrap();
        let endpoint = Endpoint::new(
            "127.0.0.1",
            server.addr().port(),
            TlsMode::Plain,
            None,
            std::time::Duration::from_secs(5),
        )
        .unwrap();
        let config = PoolConfig {
            max_connections: 1,
            pipeline_depth: 1,
            idle_timeout: std::time::Duration::from_secs(5),
            min_connections: 0,
        };
        let client = Client::new([Provider {
            pool: Pool::new(endpoint, config, Downloads::new(4)).unwrap(),
            key: "test".to_owned(),
            name: String::new(),
            priority: 0,
            backbone: None,
        }]);
        // Both the committed and the legacy lookup fail; record what each was asked.
        let failing = |seen: &std::sync::Arc<std::sync::Mutex<Vec<String>>>| {
            let seen = std::sync::Arc::clone(seen);
            let lookup: infinidysk_nntp::RepairLookup = Box::new(move |key| match key {
                RepairKey::Article(id) => {
                    seen.lock().unwrap().push(id.to_owned());
                    Some(Box::pin(async {
                        Err(infinidysk_nntp::Error::Repair(
                            "stored article is missing or corrupt",
                        ))
                    }))
                }
                RepairKey::Omitted(_) => None,
            });
            lookup
        };
        let (local, legacy) = (std::sync::Arc::default(), std::sync::Arc::default());
        client.set_repairs(failing(&local));
        let mut budget = budget();
        budget.candidates = Some(std::sync::Arc::new(failing(&legacy)));
        budget.limits.decoded_bytes = 4 * MAX_DECODED_LEN as u64;
        let body = budget.body(&client, &id).await.unwrap();
        assert_eq!(body.data.as_ref(), data);
        assert!(matches!(
            budget.body(&client, "missing@test").await,
            Err(Error::Source(infinidysk_nntp::Error::NotFound))
        ));
        for seen in [local, legacy] {
            assert_eq!(
                *seen.lock().unwrap(),
                [id.clone(), "missing@test".to_owned()]
            );
        }
    }
}
