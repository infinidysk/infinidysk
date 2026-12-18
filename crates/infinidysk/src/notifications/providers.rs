//! Watch the existing samples. Never open a connection to test a provider.
use super::Notifications;
use crate::config::NotificationEvent as Event;
use infinidysk_nntp::ProviderStats;
use std::collections::HashMap;
use std::time::{Duration, Instant};
use uuid::Uuid;

const GRACE: Duration = Duration::from_mins(5);
// Samples arrive every two seconds. Leave room for the pool's 30-second
// reconnect backoff and a handshake before treating a provider as idle.
const MAX_EVIDENCE_GAP: Duration = Duration::from_mins(1);

#[derive(Default)]
pub(crate) struct ProviderAlerts(HashMap<Uuid, Outage>);

struct Outage {
    since: Instant,
    last_evidence: Instant,
    failures: u64,
    reported: bool,
}

#[derive(Clone, Copy)]
enum Sample {
    Blocked(u64),
    Failed(u64),
    Connected,
    Idle,
}

impl ProviderAlerts {
    pub(crate) fn sample(
        &mut self,
        providers: &[ProviderStats],
        now: Instant,
        notifications: &Notifications,
    ) {
        if !notifications.tracks_providers() {
            self.0.clear();
            return;
        }
        // Only enabled providers occur in these samples. Removing a provider cannot
        // look like a recovery. Quota exhaustion alone doesn't open the breaker.
        self.0
            .retain(|id, _| providers.iter().any(|p| Uuid::try_parse(&p.key) == Ok(*id)));
        for p in providers {
            let Ok(id) = Uuid::try_parse(&p.key) else {
                continue;
            };
            let sample = if p.open_for.is_some_and(|time| !time.is_zero())
                || (p.live == 0
                    && p.paused
                        .as_ref()
                        .is_some_and(|pause| !pause.retry_in.is_zero()))
            {
                Sample::Blocked(p.connect_failures)
            } else if p.live > 0 {
                Sample::Connected
            } else if p.connect_error.is_some() {
                Sample::Failed(p.connect_failures)
            } else {
                Sample::Idle
            };
            if let Some(event) = self.observe(id, sample, now) {
                notifications.emit(event, id);
            }
        }
    }

    fn observe(&mut self, id: Uuid, sample: Sample, now: Instant) -> Option<Event> {
        if let Sample::Blocked(failures) | Sample::Failed(failures) = sample {
            let outage = self.0.entry(id).or_insert(Outage {
                since: now,
                last_evidence: now,
                failures,
                reported: false,
            });
            // A stored error is not evidence of another failure. Keep its
            // counter as a baseline so a fresh failure can start a new window.
            let fresh = failures > outage.failures;
            if failures < outage.failures {
                outage.since = now;
            }
            outage.failures = failures;
            if outage.reported || !(matches!(sample, Sample::Blocked(_)) || fresh) {
                return None;
            }
            if now.duration_since(outage.last_evidence) > MAX_EVIDENCE_GAP {
                outage.since = now;
            }
            outage.last_evidence = now;
            if now.duration_since(outage.since) >= GRACE {
                outage.reported = true;
                return Some(Event::ProviderUnavailable);
            }
        } else if let Some(outage) = self.0.get(&id) {
            if !outage.reported {
                self.0.remove(&id);
            } else if matches!(sample, Sample::Connected) {
                self.0.remove(&id);
                return Some(Event::ProviderRecovered);
            }
        }
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_idle_backup_starts_a_new_window_when_failures_resume() {
        let mut alerts = ProviderAlerts::default();
        let id = Uuid::new_v4();
        let start = Instant::now();
        assert_eq!(alerts.observe(id, Sample::Failed(1), start), None);
        let resumed = start + Duration::from_mins(6);
        assert_eq!(
            alerts.observe(
                id,
                Sample::Failed(1),
                resumed.checked_sub(Duration::from_secs(2)).unwrap()
            ),
            None
        );
        assert_eq!(alerts.observe(id, Sample::Failed(2), resumed), None);
        // Reconnects can be spaced farther apart than individual metrics samples.
        for i in 1..=10 {
            let now = resumed + Duration::from_secs(i * 30);
            assert_eq!(
                alerts.observe(
                    id,
                    Sample::Failed(i + 1),
                    now.checked_sub(Duration::from_secs(2)).unwrap()
                ),
                None
            );
            assert_eq!(
                alerts.observe(id, Sample::Failed(i + 2), now),
                (i == 10).then_some(Event::ProviderUnavailable)
            );
        }
    }

    #[test]
    fn only_sustained_outages_report_and_recover_once() {
        let mut alerts = ProviderAlerts::default();
        let id = Uuid::new_v4();
        let start = Instant::now();
        assert_eq!(alerts.observe(id, Sample::Blocked(0), start), None);
        assert_eq!(alerts.observe(id, Sample::Connected, start), None);
        for cycle in 0..2 {
            let since = start + GRACE * cycle;
            for minute in 0..5 {
                assert_eq!(
                    alerts.observe(id, Sample::Blocked(0), since + Duration::from_mins(minute)),
                    None
                );
            }
            let reported = since + GRACE;
            assert_eq!(
                alerts.observe(id, Sample::Blocked(0), reported),
                Some(Event::ProviderUnavailable)
            );
            assert_eq!(alerts.observe(id, Sample::Idle, reported), None);
            assert_eq!(alerts.observe(id, Sample::Blocked(0), reported), None);
            assert_eq!(
                alerts.observe(id, Sample::Connected, reported),
                Some(Event::ProviderRecovered)
            );
            assert_eq!(alerts.observe(id, Sample::Connected, reported), None);
        }
    }
}
