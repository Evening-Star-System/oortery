//! One-time repairs of settings Oortery itself once wrote into the user's rclone config and that have
//! since gone bad. Runs at startup, before any connection is opened, so nothing races the old value.
//!
//! Each entry names the exact value WE injected. A value the user typed themselves is left alone unless
//! it is that same dead value (which can only fail). Remove an entry once no supported release could
//! still carry it (target: 2028-01-01 for the Proton one).

use std::process::Command;

/// `(backend, key, the exact value Oortery once wrote)`.
const RETIRED: &[(&str, &str, &str)] = &[
    // Oortery up to v0.1.0-alpha.2 copied Proton's macOS client version into every Proton remote.
    // Proton retired it (2026-12-16: 422 Code=5003 "This version of the app is no longer supported").
    // Empty means rclone sends its own documented third-party value (external-drive-rclone@<ver>).
    ("protondrive", "app_version", "macos-drive@1.0.0-alpha.1"),
];

/// A stored setting that matches a retired value: `(remote, key, old value)`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Hit {
    pub remote: String,
    pub key: String,
    pub old: String,
}

/// Which remotes in an `rclone config dump` carry a retired value. Pure, so it is unit-tested.
pub fn retired_hits(dump: &serde_json::Value) -> Vec<Hit> {
    let mut hits = Vec::new();
    let Some(remotes) = dump.as_object() else {
        return hits;
    };
    for (name, cfg) in remotes {
        let backend = cfg.get("type").and_then(|v| v.as_str()).unwrap_or("");
        for (b, key, dead) in RETIRED {
            if backend != *b {
                continue;
            }
            if let Some(v) = cfg.get(*key).and_then(|v| v.as_str()) {
                if v.trim() == *dead {
                    hits.push(Hit {
                        remote: name.clone(),
                        key: (*key).to_string(),
                        old: v.to_string(),
                    });
                }
            }
        }
    }
    hits.sort_by(|a, b| a.remote.cmp(&b.remote));
    hits
}

/// Clear every retired value in the user's rclone config. Best-effort and quiet: an unreadable or
/// encrypted config, or a missing rclone, is skipped (rclone gets an empty stdin, so a password prompt
/// fails at once instead of hanging). Returns one human line per remote fixed, for the log.
pub fn heal_retired_settings() -> Vec<String> {
    let dump = match Command::new("rclone").args(["config", "dump"]).output() {
        Ok(out) if out.status.success() => out.stdout,
        _ => return Vec::new(),
    };
    let Ok(dump) = serde_json::from_slice::<serde_json::Value>(&dump) else {
        return Vec::new();
    };
    let mut done = Vec::new();
    for hit in retired_hits(&dump) {
        let ok = Command::new("rclone")
            .args([
                "config",
                "update",
                "--non-interactive",
                "--no-obscure",
                "--",
            ])
            .args([hit.remote.as_str(), hit.key.as_str(), ""])
            .output()
            .map(|o| o.status.success())
            .unwrap_or(false);
        if ok {
            done.push(format!(
                "{}: cleared the retired {} \"{}\"; rclone now sends its own",
                hit.remote, hit.key, hit.old
            ));
        } else {
            crate::diag::error(format!(
                "could not clear the retired {} on {}",
                hit.key, hit.remote
            ));
        }
    }
    done
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_the_exact_value_we_injected_is_healed() {
        let dump = serde_json::json!({
            "Proton":   { "type": "protondrive", "app_version": "macos-drive@1.0.0-alpha.1" },
            "Padded":   { "type": "protondrive", "app_version": " macos-drive@1.0.0-alpha.1 " },
            "Custom":   { "type": "protondrive", "app_version": "external-drive-me@2.0.0-stable" },
            "Empty":    { "type": "protondrive", "app_version": "" },
            "Unset":    { "type": "protondrive" },
            "NotProton":{ "type": "drive", "app_version": "macos-drive@1.0.0-alpha.1" },
        });
        let names: Vec<String> = retired_hits(&dump).into_iter().map(|h| h.remote).collect();
        assert_eq!(names, vec!["Padded", "Proton"]);
    }

    #[test]
    fn a_dump_that_is_not_an_object_heals_nothing() {
        assert!(retired_hits(&serde_json::json!([])).is_empty());
        assert!(retired_hits(&serde_json::Value::Null).is_empty());
    }
}
