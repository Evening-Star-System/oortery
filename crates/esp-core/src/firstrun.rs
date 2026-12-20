//! First run on an existing setup (multi-device-sync design step 8; audits rev 6 to 6.2): nothing is
//! pushed blind. A preview from rclone's own `check --combined` report, the person's choice about
//! files found only on this device, then the copy of record first (bisync resync, newer wins, the
//! loser kept) and every other cloud after it (made to match this folder with a backup dir, then a
//! resync so bisync has its listings), then a check of every cloud. The device snapshot (restic) is
//! taken by the caller before any of this, with the existing backup engine.

use crate::cloudlink::{Link, Mode, Resync, FILTER_LINES};
use anyhow::{Context, Result};
use serde_json::json;

/// rclone `check --combined` sorted into what the person needs to see before Start.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Preview {
    /// Only in the cloud: will come down.
    pub only_cloud: Vec<String>,
    /// Only on this device: the person chooses Upload (default) or Set aside.
    pub only_here: Vec<String>,
    /// On both and different: the newer wins (record) and the other is kept in its archive.
    pub differ: Vec<String>,
    pub same: usize,
}

/// Parse rclone's combined report, as documented in docs/content/commands/rclone_check.md:46-50 at
/// v1.76.1: `= path` identical; `- path` missing on the source, so only in the destination (the
/// cloud); `+ path` missing on the destination, so only in the source (here); `* path` differs;
/// `! path` a read or hash error.
pub fn parse_combined(lines: &[String]) -> Result<Preview> {
    let mut p = Preview::default();
    for l in lines {
        let (mark, path) = l.split_at(l.char_indices().nth(1).map(|(i, _)| i).unwrap_or(l.len()));
        let path = path.strip_prefix(' ').unwrap_or(path).to_string();
        // Oortery's own folder is filtered out of the check; never count it as the person's files.
        if path == crate::cloudlink::OORTERY_DIR
            || path.starts_with(&format!("{}/", crate::cloudlink::OORTERY_DIR))
        {
            continue;
        }
        match mark {
            "=" => p.same += 1,
            "-" => p.only_cloud.push(path),
            "+" => p.only_here.push(path),
            "*" => p.differ.push(path),
            "!" => anyhow::bail!("rclone could not read {path}; fix that before the first run"),
            _ => anyhow::bail!("unexpected line in rclone's report: {l}"),
        }
    }
    Ok(p)
}

/// The preview for one cloud: rclone's own check of this folder against it, same filters as sync.
pub fn preview(rcd: &dyn crate::engine::RcApi, link: &Link) -> Result<Preview> {
    let v = rcd
        .rc_call(
            "operations/check",
            json!({
                "srcFs": link.local,
                "dstFs": link.cloud,
                "combined": true,
                "download": link.caps.hashes.is_empty(),
                "_filter": { "FilterRule": FILTER_LINES },
            }),
        )
        .context("comparing this folder with the cloud")?;
    let lines: Vec<String> = v
        .get("combined")
        .and_then(|a| a.as_array())
        .map(|a| {
            a.iter()
                .filter_map(|s| s.as_str().map(String::from))
                .collect()
        })
        .unwrap_or_default();
    parse_combined(&lines)
}

/// What the first run did, per cloud, for the screen and Diagnostics.
#[derive(Debug, Clone, PartialEq)]
pub struct FirstRunReport {
    pub set_aside: Vec<String>,
    /// (cloud, files still differing after the run): same size and modtime but different content,
    /// which a resync cannot tell apart; both versions are kept and listed for the person.
    pub still_differ: Vec<(String, Vec<String>)>,
}

/// Run the first run. `set_aside` are the only-here files the person chose not to upload; they are
/// moved into the local archive (`stamp`), never deleted. Every rclone call carries the same filters.
pub fn run_first(
    rcd: &dyn crate::engine::RcApi,
    (record, record_mode): (&Link, Mode),
    others: &[(Link, Mode)],
    set_aside: &[String],
    stamp: &str,
) -> Result<FirstRunReport> {
    let local = std::path::Path::new(&record.local);
    let mut moved = Vec::new();
    for rel in set_aside {
        crate::shared::set_aside_local(local, rel, stamp)
            .with_context(|| format!("setting {rel} aside"))?;
        moved.push(rel.clone());
    }

    match record_mode {
        // The record first: newer wins (path2 = the record where it has no modtime); losers archived.
        Mode::TwoWay => {
            rcd.rc_call(
                "sync/bisync",
                record.bisync_params(Some(Resync::Record), false, None),
            )
            .context("first run with the copy of record")?;
        }
        // Design step 8, Copy only record (A29): bring down everything newer or missing, keeping
        // what it replaces in the local archive; then send this folder up the Copy only way (never
        // over a newer file there). bisync is never used, so no access marker is needed there.
        Mode::CopyOnly => {
            rcd.rc_call("sync/copy", record.copy_down_params())
                .context("first run with the copy of record (bringing it down)")?;
            rcd.rc_call("sync/sync", record.copy_only_params(false))
                .context("first run with the copy of record (sending this folder up)")?;
        }
    }

    // Every other cloud: make it match this folder (its extra or older files go to ITS archive, so
    // nothing long deleted comes back), then, for Two-way, resync to create bisync's listings. A
    // Copy only cloud gets no resync (design step 8).
    for (link, mode) in others {
        rcd.rc_call("sync/sync", link.copy_only_params_plain(false))
            .with_context(|| format!("bringing {} up to date", link.cloud))?;
        if *mode == Mode::TwoWay {
            rcd.rc_call(
                "sync/bisync",
                link.bisync_params(Some(Resync::Other), false, None),
            )
            .with_context(|| format!("first run with {}", link.cloud))?;
        }
    }

    // b2: check every cloud; anything still differing is listed with both versions kept.
    let mut still = Vec::new();
    for link in std::iter::once(record).chain(others.iter().map(|(l, _)| l)) {
        let rep = crate::updater::verify(rcd, link)?;
        if !rep.differ.is_empty() {
            still.push((link.cloud.clone(), rep.differ));
        }
    }
    Ok(FirstRunReport {
        set_aside: moved,
        still_differ: still,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn combined_report_is_sorted_for_the_preview() {
        let lines: Vec<String> = [
            "= same.c9r",
            "+ here only.c9r",
            "- d/cloud.c9r",
            "* doc.c9r",
            "= x",
        ]
        .iter()
        .map(|s| s.to_string())
        .collect();
        let p = parse_combined(&lines).unwrap();
        assert_eq!(p.same, 2);
        assert_eq!(p.only_here, vec!["here only.c9r".to_string()]);
        assert_eq!(p.only_cloud, vec!["d/cloud.c9r".to_string()]);
        assert_eq!(p.differ, vec!["doc.c9r".to_string()]);
        assert!(
            parse_combined(&["! bad.c9r".to_string()]).is_err(),
            "a read error stops the first run"
        );
        assert!(parse_combined(&["? odd".to_string()]).is_err());
    }
}
