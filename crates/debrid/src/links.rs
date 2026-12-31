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
use crate::gate::{Class, Urgency};
use crate::net::Fault;
use crate::remote::FileRef;

/// A new link that a host refused from the start is not replaced again for this long. More
/// links would not help, and each costs the account calls.
const RENEWAL_GAP: Duration = Duration::from_secs(30);
/// How long a definite refusal answers for the next request too.
const REFUSAL: Duration = Duration::from_secs(10);
/// How long an unused link is remembered. `TorBox` documents one hour to start a download.
const IDLE: Duration = Duration::from_hours(1);
/// Pause before new links after a used up allowance of unknown length.
const QUOTA: Duration = Duration::from_mins(15);

/// A delivery link. Whoever has it can read the file, so it is never shown.
pub(crate) struct Link {
    pub(crate) url: Url,
    /// Tells it from the links before and after it.
    pub(crate) serial: u64,
    /// It led to the file at least once.
    worked: AtomicBool,
}

impl Link {
    pub(crate) fn works(&self) {
        self.worked.store(true, Ordering::Relaxed);
    }
}

impl fmt::Debug for Link {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Link")
            .field("serial", &self.serial)
            .finish_non_exhaustive()
    }
}

type Issued = Result<Arc<Link>, Error>;
type Request = Pin<Box<dyn Future<Output = Issued> + Send>>;

#[derive(Debug, Default)]
pub(crate) struct Links(Mutex<State>);

#[derive(Debug, Default)]
struct State {
    slots: HashMap<Arc<FileRef>, Slot>,
    serials: u64,
    /// The allowance is used up: no new links before then.
    quota: Option<(Instant, Error)>,
}

#[derive(Debug)]
struct Slot {
    link: Option<Arc<Link>>,
    /// The request for the next link. It lives as long as a reader waits for it.
    request: Option<(WeakShared<Request>, Urgency)>,
    renewed: Option<Instant>,
    refusal: Option<(Instant, Error)>,
    used: Instant,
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
        refused: Option<u64>,
    ) -> Result<Source, Fault> {
        let now = Instant::now();
        let fresh = |at: Instant, span| now.duration_since(at) < span;
        self.slots
            .retain(|_, slot| slot.request.is_some() || fresh(slot.used, IDLE));
        let slot = self.slots.entry(Arc::clone(file)).or_insert_with(|| Slot {
            link: None,
            request: None,
            renewed: None,
            refusal: None,
            used: now,
        });
        slot.used = now;
        if let Some(link) = &slot.link
            && Some(link.serial) != refused
        {
            return Ok(Source::Known(Arc::clone(link)));
        }
        if let Some((until, error)) = &self.quota
            && *until > now
        {
            return Err(error.clone().into());
        }
        if let Some((at, error)) = &slot.refusal
            && fresh(*at, REFUSAL)
        {
            return Err(error.clone().into());
        }
        if let Some((request, urgency)) = &slot.request
            && let Some(request) = request.upgrade()
        {
            return Ok(Source::Request(request, urgency.clone()));
        }
        let useless = |link: &Arc<Link>| !link.worked.load(Ordering::Relaxed);
        if slot.link.as_ref().is_some_and(useless)
            && slot.renewed.is_some_and(|at| fresh(at, RENEWAL_GAP))
        {
            let error = Error::unavailable("the file host refused a new link too");
            return Err(Fault::Link(error));
        }
        slot.link = None;
        let urgency = Urgency::new(Class::ReadAhead);
        let request = request(
            Arc::clone(account),
            Arc::clone(file),
            refused.is_some(),
            urgency.clone(),
        );
        let request: Shared<Request> = request.boxed().shared();
        slot.request = request.downgrade().map(|weak| (weak, urgency.clone()));
        Ok(Source::Request(request, urgency))
    }

    fn store(&mut self, file: &FileRef, issued: Result<Url, Error>, renewal: bool) -> Issued {
        let now = Instant::now();
        self.serials += 1;
        let issued = issued.map(|url| {
            Arc::new(Link {
                url,
                serial: self.serials,
                worked: AtomicBool::new(false),
            })
        });
        if let Err(Error::Quota { until }) = issued {
            self.quota = Some((now + quota_left(until), Error::Quota { until }));
        }
        // The slot is gone if the account was suspended in between.
        if let Some(slot) = self.slots.get_mut(file) {
            slot.request = None;
            slot.link = issued.as_ref().ok().cloned();
            if renewal && issued.is_ok() {
                slot.renewed = Some(now);
            }
            let refusal = issued.as_ref().err().filter(|e| !e.is_transient());
            slot.refusal = refusal.map(|e| (now, e.clone()));
        }
        issued
    }
}

impl Links {
    fn lock(&self) -> MutexGuard<'_, State> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Forgets every link, for an account that is suspended or comes back.
    pub(crate) fn clear(&self) {
        let mut state = self.lock();
        state.slots.clear();
        state.quota = None;
    }
}

impl Inner {
    /// The link of `file`, requesting one if there is none or a file host refused the one
    /// with the serial `refused`. Readers of the same file share one request for it, which
    /// goes ahead as soon as a player waits for any of them.
    pub(crate) async fn link(
        self: &Arc<Self>,
        file: &Arc<FileRef>,
        refused: Option<u64>,
        urgency: &Urgency,
    ) -> Result<Arc<Link>, Fault> {
        let source = self.links.lock().source(self, file, refused)?;
        let (mut request, shared) = match source {
            Source::Known(link) => return Ok(link),
            Source::Request(request, shared) => (request, shared),
        };
        loop {
            tokio::select! {
                issued = &mut request => return issued.map_err(Fault::Other),
                () = urgency.raised(), if !shared.is_raised() => shared.raise(),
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
        let url = account.run(account.service_link(&urgency, &file)).await?;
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
