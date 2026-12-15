//! One window for import existence checks across every job using this client.
//! Provider admission still applies independently on every hop of the cascade.

use std::sync::{Arc, Mutex, OnceLock, PoisonError};

use super::Client;
use crate::downloads::{Downloads, Permit, Request};
use crate::pool::Pool;

/// Bound speculative work even for very large configured connection limits.
const MAX_CHECKS: usize = 256;

pub(super) struct Checks {
    slots: Arc<Downloads>,
    jobs: Mutex<usize>,
    streaming: OnceLock<Box<dyn Fn() -> bool + Send + Sync>>,
}

impl Default for Checks {
    fn default() -> Self {
        Self {
            slots: Downloads::new(1),
            jobs: Mutex::new(0),
            streaming: OnceLock::new(),
        }
    }
}

fn width(
    total_connections: usize,
    background_connections: usize,
    permits: usize,
    jobs: usize,
    streaming: bool,
) -> usize {
    // Preserve the previous aggregate allowance during playback and on small
    // pools where checks rely on pipelining. Otherwise spread across sockets,
    // leaving eight connections free across the active level for playback startup.
    let baseline = jobs.saturating_mul(16);
    let spread = if streaming {
        0
    } else {
        total_connections
            .saturating_sub(8)
            .min(background_connections)
    };
    baseline.max(spread).min(permits).clamp(1, MAX_CHECKS)
}

/// One job running its existence sample, including its time waiting for a slot.
pub struct ImportChecks<'a>(&'a Client);

impl Drop for ImportChecks<'_> {
    fn drop(&mut self) {
        self.0.update_checks(|jobs| *jobs -= 1);
    }
}

struct CheckSlot<'a> {
    client: &'a Client,
    _permit: Permit,
}

impl Drop for CheckSlot<'_> {
    fn drop(&mut self) {
        // A stream may have opened or the provider may have throttled. Shrink
        // before dropping the permit, which can hand it straight to a waiter.
        self.client.refresh_checks();
    }
}

impl ImportChecks<'_> {
    /// Upper bound for the queue's unordered set of admitted checks.
    pub const MAX: usize = MAX_CHECKS;

    /// Queue one waiter at a time, before issuing the probe. The guard
    /// spans retries and fallback, but never owns a provider ticket.
    pub async fn acquire(&self) -> impl Drop + '_ {
        // Playback can start while the initial burst still has room.
        self.0.refresh_checks();
        let permit = self
            .0
            .checks
            .slots
            .acquire(Request::Background, 1)
            .await
            .expect("the waiting client keeps the budget and its senders alive");
        CheckSlot {
            client: self.0,
            _permit: permit,
        }
    }
}

impl Client {
    /// Called on refill. Install once before starting the queue.
    pub fn set_check_streaming(&self, streaming: impl Fn() -> bool + Send + Sync + 'static) {
        let _ = self.checks.streaming.set(Box::new(streaming));
    }

    /// Count jobs in the existence sample, including those waiting for their first slot.
    pub fn begin_import_checks(&self) -> ImportChecks<'_> {
        self.update_checks(|jobs| *jobs += 1);
        ImportChecks(self)
    }

    pub(super) fn refresh_checks(&self) {
        self.update_checks(|_| {});
    }

    // Serialize snapshot and resize, including against provider changes. Slots of
    // the old generation remain charged even while its provider totals are unknown.
    fn update_checks(&self, change: impl FnOnce(&mut usize)) {
        let grew = {
            let mut jobs = self
                .checks
                .jobs
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            change(&mut jobs);
            if *jobs == 0 {
                return;
            }
            let providers = self.snapshot();
            let active = Self::active_level(&providers);
            let permits = Self::sum_permits(
                &active,
                Downloads::background_total_permits,
                Pool::background_total_permits,
            );
            let total_connections = Self::sum_permits(&active, Downloads::total_permits, |p| {
                // The permit pass synced the throttle. Divide before applying
                // a shared budget, which may be smaller than a single depth.
                p.admission().total_permits() / p.pipeline_depth()
            });
            let background_connections =
                Self::sum_permits(&active, Downloads::background_total_permits, |p| {
                    p.admission().background_total_permits() / p.pipeline_depth()
                });
            let streaming = self.checks.streaming.get().is_some_and(|f| f());
            self.checks.slots.update_limits(
                width(
                    total_connections,
                    background_connections,
                    permits,
                    *jobs,
                    streaming,
                ),
                0,
            )
        };
        if grew {
            self.checks.slots.wake_waiters();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::width;

    #[test]
    fn check_windows_preserve_small_pool_pipelining_and_leave_playback_room() {
        for (total, background, permits, jobs, idle, streaming) in [
            (0, 0, 0, 1, 1, 1),
            (1, 1, 1, 1, 1, 1),
            (3, 3, 12, 1, 12, 12),
            (10, 9, 36, 1, 16, 16),
            (10, 9, 36, 2, 32, 32),
            (10, 9, 36, 10, 36, 36),
            (32, 31, 31, 1, 24, 16),
            // Two equal-priority pools (16+16 and 20+20) reserve eight total connections,
            // not eight plus one per pool.
            (32, 30, 120, 1, 24, 16),
            (40, 38, 152, 1, 32, 16),
            // Many narrow pools still cap spread at background-admittable connections.
            (40, 30, 30, 1, 30, 16),
            (50, 49, 196, 1, 42, 16),
            (50, 49, 196, 2, 42, 32),
            (100, 99, 396, 1, 92, 16),
            (1000, 999, 3996, 1, 256, 16),
        ] {
            assert_eq!(width(total, background, permits, jobs, false), idle);
            assert_eq!(width(total, background, permits, jobs, true), streaming);
        }
    }

    #[tokio::test]
    async fn the_window_follows_shared_budgets_quota_and_a_throttled_backup() {
        use crate::{Client, Downloads, Endpoint, Pool, PoolConfig, Provider, TlsMode, Usage};
        use infinidysk_testkit::LoopbackServer;
        use std::sync::Arc;
        use std::time::Duration;

        let server = LoopbackServer::start_limited([], 2).await.unwrap();
        let usage = Arc::new(Usage::default());
        let make = |key: &str, priority, max_connections, pipeline_depth, budget| {
            let mut endpoint = Endpoint::new(
                "127.0.0.1",
                server.addr().port(),
                TlsMode::Plain,
                None,
                Duration::from_secs(5),
            )
            .unwrap();
            if priority == 0 {
                endpoint = endpoint.with_usage(Arc::clone(&usage));
            }
            let config = PoolConfig {
                max_connections,
                pipeline_depth,
                idle_timeout: Duration::from_secs(5),
                min_connections: 0,
            };
            Provider {
                pool: Pool::new(endpoint, config, budget).unwrap(),
                priority,
                key: key.into(),
                name: key.into(),
                backbone: None,
            }
        };
        let tight = Downloads::new(15);
        let client = Client::new([
            make("a", 0, 30, 4, Arc::clone(&tight)),
            make("b", 0, 30, 4, tight),
            make("c", 0, 21, 1, Downloads::new(32)),
            make("backup", 1, 50, 4, Downloads::new(200)),
        ]);
        tokio::time::timeout(Duration::from_secs(5), async {
            let checks = client.begin_import_checks();
            let capacity = || client.checks.slots.total_permits();
            // 15 from the shared group, plus 21 from c (36 total, 35 background), less eight for startup.
            assert_eq!(capacity(), 28);
            let slot = checks.acquire().await;
            usage.set_used(1);
            usage.set_cap(Some(1));
            drop(slot);
            assert_eq!(capacity(), 42);
            let slot = checks.acquire().await;
            client.prewarm(2).await;
            client.prewarm(3).await;
            drop(slot);
            assert_eq!(capacity(), 8);
            usage.set_cap(None);
            drop(checks.acquire().await);
            assert_eq!(capacity(), 28);
        })
        .await
        .unwrap();
    }

    #[tokio::test]
    async fn two_equal_priority_pools_reserve_eight_total_connections() {
        use crate::{Client, Endpoint, Pool, PoolConfig, Provider, TlsMode};
        use std::time::Duration;

        let make = |key: &str, max_connections, pipeline_depth| {
            let endpoint =
                Endpoint::new("127.0.0.1", 1, TlsMode::Plain, None, Duration::from_secs(5))
                    .unwrap();
            let config = PoolConfig {
                max_connections,
                pipeline_depth,
                idle_timeout: Duration::from_secs(5),
                min_connections: 0,
            };
            Provider {
                pool: Pool::with_own_downloads(endpoint, config).unwrap(),
                priority: 0,
                key: key.into(),
                name: key.into(),
                backbone: None,
            }
        };
        let client = Client::new([make("a", 20, 4), make("b", 20, 4)]);
        let _checks = client.begin_import_checks();
        assert_eq!(client.checks.slots.total_permits(), 32);

        client.replace([make("a", 16, 4), make("b", 16, 4)]);
        assert_eq!(client.checks.slots.total_permits(), 24);

        client.replace((0..10).map(|i| make(&format!("p{i}"), 4, 1)));
        assert_eq!(client.checks.slots.total_permits(), 30);
    }
}
