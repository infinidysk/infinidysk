//! Delivery links: one per file, shared by its readers, renewed once for all of them and
//! kept only in memory.

use std::collections::HashMap;
use std::fmt;
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use futures_util::FutureExt;
use futures_util::future::{Shared, WeakShared};
use reqwest::Url;
use tokio::time::Instant;

use crate::account::Inner;
use crate::error::Error;
use crate::gate::Urgency;
use crate::net::Fault;
use crate::remote::FileRef;

/// A new link that a host refused from the start is not replaced again for this long. More
/// links would not help, and each costs the account calls.
const RENEWAL_GAP: Duration = Duration::from_secs(30);
/// How long a definite refusal answers for the next request too.
const REFUSAL: Duration = Duration::from_secs(10);
/// How long a link is kept. Hosts refuse it earlier or later than any documented time, so
/// their word ends it, not a clock.
const KEEP: Duration = Duration::from_hours(24);
/// Pause between two looks for old slots.
const SWEEP: Duration = Duration::from_mins(1);
/// Pause before new links after a used up allowance of unknown length.
const QUOTA: Duration = Duration::from_mins(15);

/// A delivery link. Whoever has it can read the file, and at `TorBox` it holds the token of
/// the account. So it is a secret like the token itself and is never shown.
pub(crate) struct Link {
    pub(crate) url: Url,
    issued: Instant,
    /// It led to the file at least once.
    worked: AtomicBool,
}

impl Link {
    pub(crate) fn to(url: Url) -> Self {
        Self {
            url,
            issued: Instant::now(),
            worked: AtomicBool::new(false),
        }
    }

    pub(crate) fn works(&self) {
        self.worked.store(true, Ordering::Relaxed);
    }

    pub(crate) fn has_worked(&self) -> bool {
        self.worked.load(Ordering::Relaxed)
    }
}

impl fmt::Debug for Link {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Link").finish_non_exhaustive()
    }
}

/// The link to replace.
#[derive(Clone, Copy)]
pub(crate) struct Instead<'a> {
    pub(crate) link: &'a Arc<Link>,
    /// A host refused it, so nobody should use it again. Otherwise it is only suspected and
    /// stays in use until there is another one.
    pub(crate) refused: bool,
}

type Issued = Result<Arc<Link>, Fault>;
type Request = Pin<Box<dyn Future<Output = Issued> + Send>>;

#[derive(Debug, Default)]
pub(crate) struct Links(Mutex<State>);

#[derive(Debug, Default)]
struct State {
    slots: HashMap<Arc<FileRef>, Slot>,
    swept: Option<Instant>,
    /// The allowance is used up: no new links before then.
    quota: Option<(Instant, Error)>,
}

#[derive(Debug, Default)]
struct Slot {
    link: Option<Arc<Link>>,
    /// A host refused `link`.
    refused: bool,
    /// The request for the next link. It lives as long as a reader waits for it.
    request: Option<(WeakShared<Request>, Urgency)>,
    renewed: Option<Instant>,
    /// Why there is no new link, when asking again at once is no use.
    refusal: Option<(Instant, Fault)>,
}

impl Slot {
    fn is_used(&self, now: Instant) -> bool {
        let link = self.link.as_ref();
        link.is_some_and(|link| now.duration_since(link.issued) < KEEP)
            || self
                .refusal
                .as_ref()
                .is_some_and(|(at, _)| now.duration_since(*at) < REFUSAL)
            || self
                .request
                .as_ref()
                .is_some_and(|(r, _)| r.upgrade().is_some())
    }
}

/// Where the link comes from.
enum Source {
    Known(Arc<Link>),
    /// A request that others may wait for too, and its urgency.
    Request(Shared<Request>, Urgency),
}

impl State {
    fn source(
        &mut self,
        account: &Arc<Inner>,
        file: &Arc<FileRef>,
        instead: Option<Instead<'_>>,
        urgency: &Urgency,
    ) -> Result<Source, Fault> {
        let now = Instant::now();
        let fresh = |at: Instant, span| now.duration_since(at) < span;
        if self.swept.is_none_or(|at| !fresh(at, SWEEP)) {
            self.swept = Some(now);
            self.slots.retain(|_, slot| slot.is_used(now));
        }
        let slot = self.slots.entry(Arc::clone(file)).or_default();
        let current = slot.link.as_ref().filter(|link| fresh(link.issued, KEEP));
        let replaces = |link: &Arc<Link>| instead.is_some_and(|i| Arc::ptr_eq(i.link, link));
        if let Some(link) = current {
            slot.refused |= replaces(link) && instead.is_some_and(|i| i.refused);
            if !slot.refused && !replaces(link) {
                return Ok(Source::Known(Arc::clone(link)));
            }
        }
        if let Some((_, error)) = self.quota.as_ref().filter(|(until, _)| *until > now) {
            return Err(error.clone().into());
        }
        if let Some((_, fault)) = slot.refusal.as_ref().filter(|(at, _)| fresh(*at, REFUSAL)) {
            return Err(fault.clone());
        }
        if let Some((request, shared)) = &slot.request
            && let Some(request) = request.upgrade()
        {
            return Ok(Source::Request(request, shared.clone()));
        }
        let gap = slot
            .renewed
            .map(|at| RENEWAL_GAP.saturating_sub(at.elapsed()));
        if let Some(gap) = gap.filter(|gap| !gap.is_zero())
            && current.is_some_and(|link| !link.has_worked())
        {
            let error = Error::unavailable("the file host refused a new link too");
            return Err(Fault::Gap(error, gap));
        }
        let renewal = current.is_some();
        let shared = urgency.shared();
        let request = request(
            Arc::clone(account),
            Arc::clone(file),
            renewal,
            shared.clone(),
        );
        let request: Shared<Request> = request.boxed().shared();
        slot.request = request.downgrade().map(|weak| (weak, shared.clone()));
        Ok(Source::Request(request, shared))
    }

    fn store(&mut self, file: &FileRef, issued: Result<Url, Fault>, renewal: bool) -> Issued {
        let now = Instant::now();
        let issued = issued.map(|url| Arc::new(Link::to(url)));
        if let Err(Fault::Other(Error::Quota { until })) = issued {
            self.used_up(until);
        }
        // The slot is gone if the account was suspended in between.
        if let Some(slot) = self.slots.get_mut(file) {
            slot.request = None;
            match &issued {
                Ok(link) => {
                    slot.link = Some(Arc::clone(link));
                    slot.refused = false;
                    slot.refusal = None;
                    if renewal {
                        slot.renewed = Some(now);
                    }
                }
                Err(Fault::Other(error)) if error.is_transient() => {}
                Err(fault) => slot.refusal = Some((now, fault.clone())),
            }
        }
        issued
    }

    fn used_up(&mut self, until: Option<i64>) {
        self.quota = Some((Instant::now() + quota_left(until), Error::Quota { until }));
    }
}

impl Links {
    fn lock(&self) -> MutexGuard<'_, State> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Forgets every link, for an account that is suspended or comes back.
    pub(crate) fn clear(&self) {
        *self.lock() = State::default();
    }

    /// Until when no new links are made, if the allowance is used up.
    pub(crate) fn used_up_until(&self) -> Option<Instant> {
        let until = self.lock().quota.as_ref().map(|(until, _)| *until);
        until.filter(|until| *until > Instant::now())
    }

    /// Makes no new links for now, after a file host said that the allowance is used up.
    pub(crate) fn used_up(&self, until: Option<i64>) {
        self.lock().used_up(until);
    }
}

impl Inner {
    /// The link of `file`, requesting one if there is none or `instead` names the current
    /// one. Readers of the same file share one request for it, which goes ahead as soon as
    /// a player waits for any of them. `asked` is called before this waits for the service.
    pub(crate) async fn link(
        self: &Arc<Self>,
        file: &Arc<FileRef>,
        instead: Option<Instead<'_>>,
        urgency: &Urgency,
        asked: impl FnOnce(),
    ) -> Issued {
        let source = self.links.lock().source(self, file, instead, urgency)?;
        let (mut request, shared) = match source {
            Source::Known(link) => return Ok(link),
            Source::Request(request, shared) => (request, shared),
        };
        asked();
        loop {
            tokio::select! {
                biased;
                () = urgency.raised(), if !shared.is_raised() => shared.raise_like(urgency),
                issued = &mut request => return issued,
            }
        }
    }
}

async fn request(
    account: Arc<Inner>,
    file: Arc<FileRef>,
    renewal: bool,
    urgency: Urgency,
) -> Issued {
    let issued = async {
        let url = match account.new_link(&urgency, &file).await {
            // A broken answer of the service says nothing about the file.
            Err(Fault::Other(Error::Malformed(_))) => {
                return Err(
                    Error::unavailable("the debrid service sent an unexpected answer").into(),
                );
            }
            url => url?,
        };
        account.hosts.check(&url)?;
        Ok(url)
    }
    .await;
    account.links.lock().store(&file, issued, renewal)
}

fn quota_left(until: Option<i64>) -> Duration {
    let left = until.and_then(|until| {
        u64::try_from(until - jiff::Timestamp::now().as_second())
            .ok()
            .map(Duration::from_secs)
    });
    left.map_or(QUOTA, |left| {
        left.clamp(Duration::from_mins(1), Duration::from_hours(24))
    })
}
