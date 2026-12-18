//! Watch the existing samples. Never open a connection to test a provider.
use super::Notifications;
use crate::config::NotificationEvent as Event;
use infinidysk_nntp::ProviderStats;
use std::collections::HashMap;
use std::time::{Duration, Instant};
use uuid::Uuid;

const GRACE: Duration = Duration::from_mins(5);

#[derive(Default)]
pub(crate) struct ProviderAlerts(HashMap<Uuid, Outage>);

struct Outage {
    since: Instant,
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
            let sample = if p.open_for.is_some() || (p.live == 0 && p.paused.is_some()) {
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
                failures,
                reported: false,
            });
            // An idle backup can keep its last error indefinitely. After the grace
            // period require an active block or another failed connect in this sample.
            let fresh = failures > outage.failures;
            outage.failures = failures;
            if !outage.reported
                && (matches!(sample, Sample::Blocked(_)) || fresh)
                && now.duration_since(outage.since) >= GRACE
            {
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
    fn an_idle_backups_stored_error_is_not_a_new_failure() {
        let mut alerts = ProviderAlerts::default();
        let id = Uuid::new_v4();
        let start = Instant::now();
        assert_eq!(alerts.observe(id, Sample::Failed(1), start), None);
        assert_eq!(alerts.observe(id, Sample::Failed(1), start + GRACE), None);
        assert_eq!(
            alerts.observe(id, Sample::Failed(2), start + GRACE * 2),
            Some(Event::ProviderUnavailable)
        );
    }

    #[test]
    fn only_sustained_outages_report_and_recover_once() {
        let mut alerts = ProviderAlerts::default();
        let id = Uuid::new_v4();
        let start = Instant::now();
        assert_eq!(alerts.observe(id, Sample::Blocked(0), start), None);
        assert_eq!(alerts.observe(id, Sample::Connected, start), None);
        assert_eq!(alerts.observe(id, Sample::Blocked(0), start), None);
        assert_eq!(
            alerts.observe(id, Sample::Blocked(0), start + GRACE),
            Some(Event::ProviderUnavailable)
        );
        assert_eq!(alerts.observe(id, Sample::Blocked(0), start + GRACE), None);
        assert_eq!(
            alerts.observe(id, Sample::Connected, start + GRACE),
            Some(Event::ProviderRecovered)
        );
        assert_eq!(alerts.observe(id, Sample::Connected, start + GRACE), None);
        assert_eq!(alerts.observe(id, Sample::Blocked(0), start + GRACE), None);
        assert_eq!(
            alerts.observe(id, Sample::Blocked(0), start + GRACE * 2),
            Some(Event::ProviderUnavailable)
        );
        assert_eq!(alerts.observe(id, Sample::Idle, start + GRACE * 2), None);
        assert_eq!(
            alerts.observe(id, Sample::Blocked(0), start + GRACE * 3),
            None
        );
        assert_eq!(
            alerts.observe(id, Sample::Connected, start + GRACE * 3),
            Some(Event::ProviderRecovered)
        );
    }
}
