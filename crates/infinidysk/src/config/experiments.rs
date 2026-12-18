//! Experiments users may switch on.

use serde::{Deserialize, Serialize};
use utoipa::ToSchema;

/// An unfinished change users may switch on while it is measured.
#[derive(Debug, Serialize, ToSchema)]
pub struct Experiment {
    pub name: &'static str,
    pub title: &'static str,
    pub description: &'static str,
}

pub const EXPERIMENTS: [Experiment; 5] = [
    Experiment {
        name: "par2-repair",
        title: "Repair original articles with PAR2",
        description: "Repairs damaged files with their PAR2 recovery data when Arr replacement cannot, and checks degraded files before they fail. Repairs are stored on disk. Kernel and throughput validation is still pending; back up your config before enabling.",
    },
    Experiment {
        name: "par2-bucket",
        title: "Keep PAR2 repairs in S3-compatible storage",
        description: "Lets you connect your own S3-compatible bucket under Health → PAR2 and test it. Every bucket option stays off until you turn it on, and infinidysk never deletes objects in the bucket. Storage, requests and downloads may cost money with your provider.",
    },
    Experiment {
        name: "win-floor",
        title: "Deeper read-ahead for large articles",
        description: "Files posted in articles of 2.1 MB or more may keep two articles per connection in flight, so one stream can use every connection. Faster sequential reads in testing; jumping backwards may start slower.",
    },
    Experiment {
        name: "weight-large",
        title: "Large articles use a whole connection",
        description: "Articles of 2.1 MB or more count as a full connection's pipeline, so a deep pipeline cannot stack them on one connection. Matters most with a high pipeline depth.",
    },
    Experiment {
        name: crate::client_delete::EXPERIMENT,
        title: "Delete downloads from file managers",
        description: "Lets WebDAV and FUSE mount clients delete folders and files of downloads in categories no Arr uses. Deletes are permanent. Downloads an Arr imported, Arr categories and files being played cannot be deleted.",
    },
];

/// Keeps names from [`EXPERIMENTS`] once each; others (retired, or a typo) are dropped.
pub(super) fn known_experiments<'de, D: serde::Deserializer<'de>>(
    d: D,
) -> Result<Vec<String>, D::Error> {
    let names = Vec::<String>::deserialize(d)?;
    Ok(EXPERIMENTS
        .iter()
        .filter(|e| names.iter().any(|n| n == e.name))
        .map(|e| e.name.to_owned())
        .collect())
}
