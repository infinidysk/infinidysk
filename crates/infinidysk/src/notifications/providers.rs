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
    reported: bool,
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
            let down = p.open_for.is_some()
                || (p.live == 0 && (p.paused.is_some() || p.connect_error.is_some()));
            // A past connection or an expired breaker alone cannot prove recovery.
            if let Some(event) = self.observe(id, down, p.live > 0, now) {
                notifications.emit(event, id);
            }
        }
    }

    fn observe(&mut self, id: Uuid, down: bool, connected: bool, now: Instant) -> Option<Event> {
        if down {
            let outage = self.0.entry(id).or_insert(Outage {
                since: now,
                reported: false,
            });
            if !outage.reported && now.duration_since(outage.since) >= GRACE {
                outage.reported = true;
                return Some(Event::ProviderUnavailable);
            }
        } else if let Some(outage) = self.0.get(&id) {
            if !outage.reported {
                self.0.remove(&id);
            } else if connected {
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
    fn only_sustained_outages_report_and_recover_once() {
        let mut alerts = ProviderAlerts::default();
        let id = Uuid::new_v4();
        let start = Instant::now();
        assert_eq!(alerts.observe(id, true, false, start), None);
        assert_eq!(alerts.observe(id, false, true, start), None);
        assert_eq!(alerts.observe(id, true, false, start), None);
        assert_eq!(
            alerts.observe(id, true, false, start + GRACE),
            Some(Event::ProviderUnavailable)
        );
        assert_eq!(alerts.observe(id, true, false, start + GRACE), None);
        assert_eq!(
            alerts.observe(id, false, true, start + GRACE),
            Some(Event::ProviderRecovered)
        );
        assert_eq!(alerts.observe(id, false, true, start + GRACE), None);
        assert_eq!(alerts.observe(id, true, false, start + GRACE), None);
        assert_eq!(
            alerts.observe(id, true, false, start + GRACE * 2),
            Some(Event::ProviderUnavailable)
        );
        assert_eq!(alerts.observe(id, false, false, start + GRACE * 2), None);
        assert_eq!(alerts.observe(id, true, false, start + GRACE * 3), None);
        assert_eq!(
            alerts.observe(id, false, true, start + GRACE * 3),
            Some(Event::ProviderRecovered)
        );
    }
}
