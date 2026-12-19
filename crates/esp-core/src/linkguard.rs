//! Generic guards around a bisync run (multi-device-sync design step 2, audits rev 6.4/6.5), the same
//! for every remote:
//! - before a run, every file bisync's last listing had in the cloud but the cloud no longer lists
//!   is looked up directly (`operations/stat`, filesOnly: an object lookup, not a listing). If any
//!   still exists, the listing lagged: the run must not go ahead, or bisync would delete it locally.
//! - after a run, every file in the local listing must be found in the cloud under its exact name;
//!   a remote that hid or rewrote a name is caught here, before the next run reads it as a delete.
//!
//! Listings are bisync's own files (cmd/bisync/listing.go: `%s %8d %s %s %s %q` per line).

use anyhow::{bail, Context, Result};
use serde_json::json;
use std::collections::HashSet;

/// The paths in a bisync listing file. Any line that does not parse fails the whole read, so a
/// guard can never pass on a listing it could not understand.
pub fn parse_listing(text: &str) -> Result<Vec<String>> {
    let mut out = Vec::new();
    for (n, line) in text.lines().enumerate() {
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        // The first field is the entry's kind: `-` a file, `d` a directory (with createEmptySrcDirs).
        if !line.starts_with('-') {
            continue;
        }
        let q = line
            .find('"')
            .with_context(|| format!("listing line {} has no quoted path", n + 1))?;
        let path: String = serde_json::from_str(&line[q..]).with_context(|| {
            format!(
                "listing line {} has a path this reader cannot decode",
                n + 1
            )
        })?;
        out.push(path);
    }
    Ok(out)
}

/// Expected paths that are not present, in input order.
pub fn missing(expected: &[String], present: &HashSet<String>) -> Vec<String> {
    expected
        .iter()
        .filter(|p| !present.contains(*p))
        .cloned()
        .collect()
}

/// Every file path the remote lists under `fs` (recursive).
pub fn list_files(rcd: &dyn crate::engine::RcApi, fs: &str) -> Result<HashSet<String>> {
    let v = rcd.rc_call(
        "operations/list",
        json!({ "fs": fs, "remote": "", "opt": { "recurse": true, "filesOnly": true, "noModTime": true, "noMimeType": true } }),
    )?;
    Ok(v.get("list")
        .and_then(|l| l.as_array())
        .map(|a| {
            a.iter()
                .filter_map(|e| e.get("Path").and_then(|p| p.as_str()).map(String::from))
                .collect()
        })
        .unwrap_or_default())
}

/// Does `remote` exist as a file under `fs`? A direct lookup, never a listing.
pub fn stat_exists(rcd: &dyn crate::engine::RcApi, fs: &str, remote: &str) -> Result<bool> {
    let v = rcd.rc_call(
        "operations/stat",
        json!({ "fs": fs, "remote": remote, "opt": { "filesOnly": true } }),
    )?;
    Ok(v.get("item").map(|i| !i.is_null()).unwrap_or(false))
}

/// Outcome of a guard.
#[derive(Debug, Clone, PartialEq)]
pub enum Guard {
    Ok,
    /// The cloud listing omitted files that still exist: do not run now, try later.
    ListingLagged(Vec<String>),
    /// Files uploaded under these names cannot be found under them: offer Copy only, list names.
    NamesLost(Vec<String>),
}

/// Before a run: compare the last cloud listing bisync saved with what the cloud lists now, and
/// look up each vanished file directly.
pub fn before_run(
    rcd: &dyn crate::engine::RcApi,
    cloud_fs: &str,
    prior_listing2: &str,
) -> Result<Guard> {
    let prior = parse_listing(prior_listing2)?;
    let now = list_files(rcd, cloud_fs)?;
    let mut lagged = Vec::new();
    for p in missing(&prior, &now) {
        if stat_exists(rcd, cloud_fs, &p)? {
            lagged.push(p);
        }
    }
    Ok(if lagged.is_empty() {
        Guard::Ok
    } else {
        Guard::ListingLagged(lagged)
    })
}

/// After a run: every file in bisync's new local listing must exist in the cloud under its name.
pub fn after_run(
    rcd: &dyn crate::engine::RcApi,
    cloud_fs: &str,
    new_listing1: &str,
) -> Result<Guard> {
    let local = parse_listing(new_listing1)?;
    let now = list_files(rcd, cloud_fs)?;
    let mut lost = Vec::new();
    for p in missing(&local, &now) {
        if !stat_exists(rcd, cloud_fs, &p)? {
            lost.push(p);
        }
    }
    Ok(if lost.is_empty() {
        Guard::Ok
    } else {
        Guard::NamesLost(lost)
    })
}

/// Read a listing file bisync reported (`listing1` / `listing2` in its rc reply).
pub fn read_listing_file(path: &str) -> Result<String> {
    let s =
        std::fs::read_to_string(path).with_context(|| format!("reading bisync listing {path}"))?;
    if !s.starts_with("# bisync listing") {
        bail!("{path} is not a bisync listing");
    }
    Ok(s)
}

#[cfg(test)]
mod tests {
    use super::*;

    const L: &str = "# bisync listing v1 from 2026-12-19 12:00:00.000000000 UTC\n\
- 5 md5:abc - 2026-12-19T12:00:00.000000000+0000 \"doc.c9r\"\n\
d 0 - - 2026-12-19T12:00:00.000000000+0000 \"d\"\n\
- 1 - - 2026-12-19T12:00:00.000000000+0000 \"d/caf\\u00e9 \\\"x\\\".c9r\"\n";

    #[test]
    fn listing_paths_are_decoded_and_bad_lines_fail_closed() {
        assert_eq!(
            parse_listing(L).unwrap(),
            vec!["doc.c9r".to_string(), "d/caf\u{e9} \"x\".c9r".to_string()]
        );
        assert!(parse_listing("- 1 - - t no-quotes\n").is_err());
        assert!(
            parse_listing("- 1 - - t \"\\xff\"\n").is_err(),
            "Go-only escapes must not pass silently"
        );
    }

    #[test]
    fn missing_keeps_order_and_ignores_extras() {
        let present: HashSet<String> = ["b", "z"].iter().map(|s| s.to_string()).collect();
        assert_eq!(
            missing(&["a".into(), "b".into(), "c".into()], &present),
            vec!["a".to_string(), "c".to_string()]
        );
    }
}
