//! Outbound notifications to chat and push services.

pub mod adapters;

mod delivery;
mod dispatch;
pub(crate) mod transport;

pub(crate) use dispatch::{NotificationStatus, Notifications};

mod providers;
pub(crate) use providers::ProviderAlerts;
