//! Experiments users may switch on.

use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use utoipa::ToSchema;

use super::{Override, env_sets, overrides_path, set};

/// An unfinished change users may switch on while it is measured.
#[derive(Debug, Serialize, ToSchema)]
pub struct Experiment {
    pub name: &'static str,
    pub title: &'static str,
    pub description: &'static str,
}

pub const EXPERIMENTS: [Experiment; 3] = [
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
];

/// Old opt-ins and the switches that replaced them.
const PROMOTED: [(&str, [&str; 2]); 2] = [
    ("par2-repair", ["health", "par2_repair"]),
    ("client-delete", ["webdav", "client_delete"]),
];

pub(crate) fn promoted_experiment(name: &str) -> bool {
    PROMOTED.iter().any(|(old, _)| name == *old)
}

/// An old environment opt-in still locks the switch. Apply it inside a whole-section
/// override if present, since two overlapping overrides would prevent saves.
pub(super) fn apply_promoted(env: &mut Vec<Override>, extra: &str) {
    for (name, [section, field]) in PROMOTED {
        let variable = if env.iter().any(|o| {
            o.path == ["experiments"]
                && o.value
                    .as_array()
                    .is_some_and(|names| names.iter().any(|n| n == name))
        }) {
            "INFINIDYSK__EXPERIMENTS"
        } else if extra.split(',').any(|n| n.trim() == name) {
            "INFINIDYSK_EXPERIMENTS"
        } else {
            continue;
        };
        let setting = format!("INFINIDYSK__{section}__{field}").to_ascii_uppercase();
        tracing::warn!(variable, name, %setting, "experiment retired, use the setting instead");
        // An explicit refusal must always win for permanent deletes. PAR2 keeps its
        // original precedence because its process-wide flag is additive.
        if name == "client-delete"
            && env.iter().any(|o| {
                o.path == [section, field] || (o.path == [section] && o.value.get(field).is_some())
            })
        {
            continue;
        }
        let path = [section, field].map(str::to_owned).to_vec();
        if let Some(parent) = env.iter_mut().find(|o| o.path == [section]) {
            set(&mut parent.value, &path[1..], true.into());
        } else {
            env.retain(|o| o.path != path);
            env.push(Override {
                path,
                value: true.into(),
            });
        }
    }
}

/// Move saved opt-ins before filtering the experiment list. The next save writes
/// both changes together. If a variable replaces the list, the editable switch
/// decides. A locked switch must preserve the saved opt-in behind the override.
pub(super) fn move_opt_ins(stored: &Map<String, Value>, env: &[Override]) -> Value {
    let mut tree = Value::Object(stored.clone());
    for (name, path) in PROMOTED {
        let Some(Value::Array(names)) = tree.get_mut("experiments") else {
            break;
        };
        let before = names.len();
        names.retain(|n| n != name);
        if names.len() < before
            && (!env_sets(env, ["experiments"]) || overrides_path(env, &path))
            && tree.get(path[0]).and_then(|s| s.get(path[1])).is_none()
        {
            set(&mut tree, &path.map(str::to_owned), true.into());
        }
    }
    tree
}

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
