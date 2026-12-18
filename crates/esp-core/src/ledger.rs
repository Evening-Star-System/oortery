//! The upload ledger: what rclone has REPORTED about waiting uploads, per fs string.
//!
//! Oortery never reads rclone's cache files. Every entry here is set from an rclone answer (vfs/queue
//! and vfs/stats of a mount or a serve-check), so Oortery can tell which unmounted remotes still have
//! uploads waiting without connecting to every cloud, and so the cache-root switch can wait until
//! nothing waits anywhere. When in doubt an entry reads Unchecked, which blocks the switch: the ledger
//! fails toward keeping files, never toward losing them.

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::path::PathBuf;

/// What rclone last reported for one fs.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum State {
    /// rclone reported uploads waiting.
    Waiting,
    /// rclone reported nothing waiting (in the session named by `session`).
    Drained,
    /// Not checked since it last mattered (new remote, first run, or after an unclean exit).
    Unchecked,
    /// The remote was removed while rclone could not be asked; whatever was waiting stays in rclone's
    /// cache.
    Orphaned,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Entry {
    /// The remote's name (the part of the fs string before ':').
    pub name: String,
    pub state: State,
    #[serde(default)]
    pub files: usize,
    #[serde(default)]
    pub bytes: i64,
    /// The cache path exactly as rclone reported it in vfs/stats, if it ever did.
    #[serde(default)]
    pub cache_path: Option<String>,
    /// The session that last set this entry.
    #[serde(default)]
    pub session: String,
    #[serde(default)]
    pub seen_at: i64,
    #[serde(default)]
    pub last_error: Option<String>,
    /// Oortery has mounted, synced or served this fs (used remotes can never be excluded).
    #[serde(default)]
    pub used: bool,
    /// The person said they do not use this remote with Oortery (only allowed when `!used`).
    #[serde(default)]
    pub excluded: bool,
    /// Consecutive Unknown answers, for backoff.
    #[serde(default)]
    pub fails: u32,
    /// Do not background-check before this time (backoff after Unknown).
    #[serde(default)]
    pub next_check_at: i64,
}

impl Entry {
    fn new(name: &str) -> Entry {
        Entry {
            name: name.to_string(),
            state: State::Unchecked,
            files: 0,
            bytes: 0,
            cache_path: None,
            session: String::new(),
            seen_at: 0,
            last_error: None,
            used: false,
            excluded: false,
            fails: 0,
            next_check_at: 0,
        }
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Ledger {
    /// fs string ("name:" or "name:root") to entry.
    #[serde(default)]
    pub entries: BTreeMap<String, Entry>,
    /// The session that wrote the last orderly exit.
    #[serde(default)]
    pub clean_exit: Option<String>,
    /// The session currently running (written at start).
    #[serde(default)]
    pub running: Option<String>,
}

/// What one rclone answer said about an fs.
#[derive(Clone, Debug, PartialEq)]
pub enum Observation {
    Waiting {
        files: usize,
        bytes: i64,
        cache_path: Option<String>,
    },
    Drained {
        cache_path: Option<String>,
    },
    Unknown {
        why: String,
    },
}

/// Backoff after consecutive Unknown answers: 1, 2, 4, then 7 days.
pub fn backoff_secs(fails: u32) -> i64 {
    const DAY: i64 = 86_400;
    match fails {
        0 => 0,
        1 => DAY,
        2 => 2 * DAY,
        3 => 4 * DAY,
        _ => 7 * DAY,
    }
}

/// The remote name of an fs string.
pub fn name_of(fs: &str) -> &str {
    fs.split(':').next().unwrap_or(fs)
}

impl Ledger {
    /// Apply one rclone answer. Returns whether anything changed (so the caller writes only then).
    pub fn observe(&mut self, fs: &str, obs: &Observation, session: &str, now: i64) -> bool {
        let before = self.entries.get(fs).cloned();
        let e = self
            .entries
            .entry(fs.to_string())
            .or_insert_with(|| Entry::new(name_of(fs)));
        match obs {
            Observation::Waiting {
                files,
                bytes,
                cache_path,
            } => {
                e.state = State::Waiting;
                e.files = *files;
                e.bytes = *bytes;
                if cache_path.is_some() {
                    e.cache_path = cache_path.clone();
                }
                e.last_error = None;
                e.fails = 0;
                e.next_check_at = 0;
            }
            Observation::Drained { cache_path } => {
                e.state = State::Drained;
                e.files = 0;
                e.bytes = 0;
                if cache_path.is_some() {
                    e.cache_path = cache_path.clone();
                }
                e.last_error = None;
                e.fails = 0;
                e.next_check_at = 0;
            }
            Observation::Unknown { why } => {
                // An answer we could not get never clears what we knew: a Waiting entry stays Waiting.
                if e.state == State::Drained {
                    e.state = State::Unchecked;
                }
                e.last_error = Some(why.clone());
                e.fails = e.fails.saturating_add(1);
                e.next_check_at = now + backoff_secs(e.fails);
            }
        }
        e.session = session.to_string();
        let changed = before.as_ref().map(|b| {
            (
                b.state,
                b.files,
                b.bytes,
                &b.cache_path,
                &b.last_error,
                b.fails,
            )
        }) != Some((
            e.state,
            e.files,
            e.bytes,
            &e.cache_path,
            &e.last_error,
            e.fails,
        ));
        if changed {
            e.seen_at = now;
        }
        changed
    }

    /// Note that Oortery mounted, synced or served this fs. Returns whether anything changed.
    pub fn mark_used(&mut self, fs: &str) -> bool {
        let e = self
            .entries
            .entry(fs.to_string())
            .or_insert_with(|| Entry::new(name_of(fs)));
        let changed = !e.used || e.excluded;
        e.used = true;
        e.excluded = false;
        changed
    }

    /// The person says they do not use `name` with Oortery. Refused for a remote Oortery has used.
    pub fn exclude(&mut self, name: &str) -> Result<(), &'static str> {
        let mine: Vec<&mut Entry> = self
            .entries
            .values_mut()
            .filter(|e| e.name == name)
            .collect();
        if mine.iter().any(|e| e.used) {
            return Err("Oortery has used this remote, so it must be checked");
        }
        for e in mine {
            e.excluded = true;
        }
        Ok(())
    }

    /// Start a session. After an unclean previous exit, everything that session touched and every
    /// Drained entry it did not re-confirm becomes Unchecked (a crash can leave uploads the last poll
    /// never saw). Every configured remote gets an entry for the fs Oortery mounts it with and, once,
    /// for the bare `name:` (a VFS there reloads uploads left under any earlier landing root). Removed
    /// remotes' entries stay only when Orphaned.
    pub fn begin_session(&mut self, session: &str, remotes: &[(String, String)]) {
        let previous = self.running.take();
        let unclean = previous.is_some() && self.clean_exit != previous;
        if unclean {
            for e in self.entries.values_mut() {
                let touched = e.state == State::Drained || Some(&e.session) == previous.as_ref();
                if touched && e.state != State::Waiting && e.state != State::Orphaned {
                    e.state = State::Unchecked;
                }
            }
        }
        for (name, fs) in remotes {
            for key in [fs.clone(), format!("{name}:")] {
                self.entries.entry(key).or_insert_with(|| Entry::new(name));
            }
        }
        let names: Vec<&str> = remotes.iter().map(|(n, _)| n.as_str()).collect();
        self.entries
            .retain(|_, e| names.contains(&e.name.as_str()) || e.state == State::Orphaned);
        self.running = Some(session.to_string());
    }

    /// Record an orderly exit of `session`.
    pub fn end_session(&mut self, session: &str) {
        self.clean_exit = Some(session.to_string());
        self.running = None;
    }

    /// Entries that keep the cache root from switching, with a plain reason each.
    pub fn blockers(&self) -> Vec<(String, String)> {
        self.entries
            .iter()
            .filter(|(_, e)| !e.excluded)
            .filter_map(|(fs, e)| {
                let why = match e.state {
                    State::Drained => return None,
                    State::Waiting => format!("{} uploads waiting", e.files),
                    State::Orphaned => "unsent files from a removed remote".to_string(),
                    State::Unchecked => match &e.last_error {
                        Some(err) => format!("could not be checked: {err}"),
                        None => "not checked yet".to_string(),
                    },
                };
                Some((fs.clone(), why))
            })
            .collect()
    }

    /// fs strings to check in the background now (Unchecked, not excluded, past their backoff).
    pub fn due_checks(&self, now: i64) -> Vec<String> {
        self.entries
            .iter()
            .filter(|(_, e)| !e.excluded && e.state == State::Unchecked && e.next_check_at <= now)
            .map(|(fs, _)| fs.clone())
            .collect()
    }

    /// Mark everything recorded for `name` Orphaned (the remote was removed while rclone could not be
    /// asked). `cache` is where rclone keeps that remote's cache, recorded where no check said so.
    pub fn orphan(&mut self, name: &str, cache: Option<String>) {
        for e in self.entries.values_mut().filter(|e| e.name == name) {
            if e.state != State::Drained {
                e.state = State::Orphaned;
                if e.cache_path.is_none() {
                    e.cache_path = cache.clone();
                }
            }
        }
        self.entries
            .retain(|_, e| e.name != name || e.state == State::Orphaned);
    }

    /// Drop everything for `name` (removed with nothing waiting).
    pub fn forget(&mut self, name: &str) {
        self.entries.retain(|_, e| e.name != name);
    }

    /// Orphaned entries for `name`, if any (shown when a remote of that name is added again).
    pub fn orphaned(&self, name: &str) -> Vec<&Entry> {
        self.entries
            .values()
            .filter(|e| e.name == name && e.state == State::Orphaned)
            .collect()
    }
}

/// `$XDG_DATA_HOME/oortery` (or `~/.local/share/oortery`).
pub fn data_dir() -> Option<PathBuf> {
    let base = match std::env::var_os("XDG_DATA_HOME").filter(|v| !v.is_empty()) {
        Some(v) => PathBuf::from(v),
        None => PathBuf::from(std::env::var_os("HOME")?).join(".local/share"),
    };
    Some(base.join("oortery"))
}

fn path() -> Result<PathBuf> {
    Ok(data_dir()
        .context("no home directory for the upload ledger")?
        .join("uploads.json"))
}

/// Load the ledger; a missing file is an empty ledger. A damaged one is set aside (never deleted) and
/// an empty ledger returned, which reads everything as Unchecked: the safe direction.
pub fn load() -> Ledger {
    let Ok(p) = path() else {
        return Ledger::default();
    };
    match std::fs::read_to_string(&p) {
        Ok(text) => serde_json::from_str(&text).unwrap_or_else(|_| {
            let _ = std::fs::rename(&p, p.with_extension("json.damaged"));
            Ledger::default()
        }),
        Err(_) => Ledger::default(),
    }
}

/// Write the ledger atomically (temp file, fsync, rename, fsync the dir).
pub fn save(l: &Ledger) -> Result<()> {
    let p = path()?;
    let body = serde_json::to_vec_pretty(l)?;
    crate::cachedir::write_atomic(&p, &body)
}

/// Load, apply `f`, and save only when `f` reports a change.
pub fn update(f: impl FnOnce(&mut Ledger) -> bool) -> Result<bool> {
    let mut l = load();
    let changed = f(&mut l);
    if changed {
        save(&l)?;
    }
    Ok(changed)
}

/// A random id for this process's session.
pub fn new_session_id() -> String {
    let mut buf = [0u8; 8];
    let _ = getrandom::getrandom(&mut buf);
    buf.iter().map(|b| format!("{b:02x}")).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn remotes() -> Vec<(String, String)> {
        vec![
            ("Internxt".into(), "Internxt:".into()),
            ("R2".into(), "R2:bucket".into()),
        ]
    }

    #[test]
    fn a_remote_is_checked_in_the_background_at_most_once_per_session() {
        let mut l = Ledger::default();
        l.begin_session("s1", &remotes());
        let now = 1_000;
        let due = l.due_checks(now);
        assert_eq!(due.len(), 3, "{due:?}");
        // Every answer the background pass can get takes the entry out of this session's checks.
        l.observe(
            "Internxt:",
            &Observation::Unknown {
                why: "sign-in".into(),
            },
            "s1",
            now,
        );
        l.observe(
            "R2:bucket",
            &Observation::Waiting {
                files: 1,
                bytes: 1,
                cache_path: None,
            },
            "s1",
            now,
        );
        l.observe("R2:", &Observation::Drained { cache_path: None }, "s1", now);
        assert!(l.due_checks(now).is_empty());
        assert!(
            l.due_checks(now + 3_600).is_empty(),
            "later the same session"
        );
    }

    #[test]
    fn bootstrap_marks_every_remote_unchecked_including_bare_name() {
        let mut l = Ledger::default();
        l.begin_session("s1", &remotes());
        assert_eq!(l.entries["Internxt:"].state, State::Unchecked);
        assert_eq!(l.entries["R2:bucket"].state, State::Unchecked);
        assert_eq!(l.entries["R2:"].state, State::Unchecked);
        assert_eq!(l.blockers().len(), 3);
    }

    #[test]
    fn observe_writes_only_on_change_and_unknown_never_clears_waiting() {
        let mut l = Ledger::default();
        let w = Observation::Waiting {
            files: 11,
            bytes: 12,
            cache_path: Some("/c/vfs/Internxt".into()),
        };
        assert!(l.observe("Internxt:", &w, "s1", 10));
        assert!(
            !l.observe("Internxt:", &w, "s1", 20),
            "same answer, no write"
        );
        let u = Observation::Unknown {
            why: "offline".into(),
        };
        assert!(l.observe("Internxt:", &u, "s1", 30));
        assert_eq!(l.entries["Internxt:"].state, State::Waiting);
        assert_eq!(l.entries["Internxt:"].files, 11);
        let d = Observation::Drained { cache_path: None };
        assert!(l.observe("Internxt:", &d, "s1", 40));
        assert_eq!(l.entries["Internxt:"].state, State::Drained);
        assert_eq!(
            l.entries["Internxt:"].cache_path.as_deref(),
            Some("/c/vfs/Internxt"),
            "a reported path is kept"
        );
        assert!(l.observe("Internxt:", &u, "s1", 50));
        assert_eq!(l.entries["Internxt:"].state, State::Unchecked);
    }

    #[test]
    fn unclean_exit_demotes_what_the_crashed_session_touched() {
        let mut l = Ledger::default();
        l.begin_session("s1", &remotes());
        l.observe(
            "Internxt:",
            &Observation::Drained { cache_path: None },
            "s1",
            1,
        );
        l.observe(
            "R2:bucket",
            &Observation::Drained { cache_path: None },
            "s1",
            1,
        );
        l.end_session("s1");
        l.begin_session("s2", &remotes());
        assert_eq!(
            l.entries["Internxt:"].state,
            State::Drained,
            "clean exit keeps Drained"
        );
        // s2 crashes (no end_session); s3 starts.
        l.begin_session("s3", &remotes());
        assert_eq!(l.entries["Internxt:"].state, State::Unchecked);
        assert_eq!(l.entries["R2:bucket"].state, State::Unchecked);
    }

    #[test]
    fn exclusion_only_for_unused_remotes_and_backoff_grows() {
        let mut l = Ledger::default();
        l.begin_session("s1", &remotes());
        l.mark_used("Internxt:");
        assert!(l.exclude("Internxt").is_err());
        assert!(l.exclude("R2").is_ok());
        assert!(l.blockers().iter().all(|(fs, _)| !fs.starts_with("R2")));
        let u = Observation::Unknown {
            why: "token expired".into(),
        };
        l.observe("Internxt:", &u, "s1", 100);
        assert_eq!(l.entries["Internxt:"].next_check_at, 100 + 86_400);
        l.observe("Internxt:", &u, "s1", 200);
        assert_eq!(l.entries["Internxt:"].next_check_at, 200 + 2 * 86_400);
        assert!(l.due_checks(300).is_empty() || !l.due_checks(300).contains(&"Internxt:".into()));
        assert_eq!(backoff_secs(9), 7 * 86_400);
    }

    #[test]
    fn removed_remotes_keep_only_orphaned_entries() {
        let mut l = Ledger::default();
        l.begin_session("s1", &remotes());
        l.observe(
            "R2:bucket",
            &Observation::Waiting {
                files: 2,
                bytes: 5,
                cache_path: None,
            },
            "s1",
            1,
        );
        l.orphan("R2", Some("/c/vfs/R2".into()));
        // Both R2 entries: the Waiting one and the unchecked bare "R2:" (it may hold files too).
        assert_eq!(l.orphaned("R2").len(), 2);
        l.begin_session("s2", &[("Internxt".into(), "Internxt:".into())]);
        assert!(
            l.entries.contains_key("R2:bucket"),
            "orphaned entry survives"
        );
        assert!(
            l.entries.contains_key("R2:"),
            "both orphaned entries survive"
        );
        l.forget("R2");
        assert!(l.orphaned("R2").is_empty());
    }
}
