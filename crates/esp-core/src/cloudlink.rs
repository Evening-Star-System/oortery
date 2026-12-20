//! The link between a Shared folder on the updater and one cloud folder (multi-device-sync S4).
//! Two-way = rclone `sync/bisync` (rc, cmd/bisync/rc.go at v1.76.1); Copy only = `sync/sync` with a
//! backup dir. Every option is chosen from what rclone reports for the remote (`operations/fsinfo`)
//! or from the person's choice, never from a remote type or provider name (owner, 2026-12-19).

use anyhow::{Context, Result};
use serde_json::{json, Value};

/// What rclone reports a remote can do, read from `operations/fsinfo`.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Caps {
    pub hashes: Vec<String>,
    /// True when the remote keeps real modification times (Precision is not ModTimeNotSupported).
    pub modtime: bool,
    /// Server-side Move or Copy: needed for a backup dir on the same remote.
    pub server_move_or_copy: bool,
}

/// rclone's fs.ModTimeNotSupported is 100 years; any precision at or above this means "none".
const MODTIME_NOT_SUPPORTED_NS: i128 = 100 * 365 * 24 * 3600 * 1_000_000_000;

impl Caps {
    pub fn from_fsinfo(v: &Value) -> Caps {
        let hashes = v
            .get("Hashes")
            .and_then(Value::as_array)
            .map(|a| {
                a.iter()
                    .filter_map(|h| h.as_str().map(String::from))
                    .collect()
            })
            .unwrap_or_default();
        let precision = v.get("Precision").and_then(Value::as_i64).map(i128::from);
        let feat = |k: &str| {
            v.get("Features")
                .and_then(|f| f.get(k))
                .and_then(Value::as_bool)
                == Some(true)
        };
        Caps {
            hashes,
            modtime: matches!(precision, Some(p) if p < MODTIME_NOT_SUPPORTED_NS),
            server_move_or_copy: feat("Move") || feat("Copy"),
        }
    }

    /// bisync `compare`: size always, modtime where kept, checksum where the remote has a hash.
    pub fn compare(&self) -> String {
        let mut c = vec!["size"];
        if self.modtime {
            c.push("modtime");
        }
        if !self.hashes.is_empty() {
            c.push("checksum");
        }
        c.join(",")
    }

    /// Winner keeps the real name: newest where both sides keep modtimes, else the updater's
    /// folder (Path1), because `newer` without modtimes would rename BOTH (resolve.go:100-110).
    pub fn conflict_resolve(&self) -> &'static str {
        if self.modtime {
            "newer"
        } else {
            "path1"
        }
    }
}

/// The person's per-cloud choice.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Mode {
    TwoWay,
    CopyOnly,
}

/// Which first-run resync applies to this cloud (design step 8).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Resync {
    /// The copy of record: newest wins, or the record (Path2) where it has no modtime.
    Record,
    /// Every other cloud: the updater's folder (already matching the record) wins.
    Other,
}

/// Paths and settings for one (folder, cloud) pair.
#[derive(Debug, Clone)]
pub struct Link {
    pub local: String,
    pub cloud: String,
    pub local_archive: String,
    pub cloud_archive: String,
    pub filters_file: String,
    pub workdir: String,
    pub max_delete_pct: i64,
    pub caps: Caps,
}

/// The excludes every call for a Shared folder carries (bisync filtersFile, design step 9).
pub const FILTER_LINES: &[&str] = &[
    "- .stfolder/**",
    "- .stfolder",
    "- .stignore",
    "- .stversions/**",
    "- .syncthing.*.tmp",
    "- ~syncthing~*.tmp",
    "- *.rclone-backup-*",
    "- *.partial",
    "- /.oortery/**",
];

/// Oortery's own folder inside every folder it keeps in step (archive, updater note, access marker),
/// hidden and excluded from every transfer (multi-device-sync rev 6.7).
pub const OORTERY_DIR: &str = ".oortery";
/// bisync's access-check file (`checkFilename`), kept at `.oortery/oortery-check` on both sides. A
/// distinctive name, because bisync matches it by file name anywhere in the listing.
pub const ACCESS_MARKER: &str = "oortery-check";

/// The filters for bisync only: the access marker is let back in (bisync cannot check a file its
/// filters hide, rclone bisync docs "How --check-access handles filters"), then everything else of
/// Oortery's own is kept out. Every other transfer uses FILTER_LINES alone.
pub fn bisync_filter_lines() -> Vec<String> {
    let mut v = vec![format!("+ /{OORTERY_DIR}/{ACCESS_MARKER}")];
    v.extend(FILTER_LINES.iter().map(|l| l.to_string()));
    v
}

/// `<fs>/<sub>` for an rclone fs string, whether or not it already has a path after the colon.
pub fn fs_join(fs: &str, sub: &str) -> String {
    let fs = fs.trim_end_matches('/');
    if fs.ends_with(':') {
        format!("{fs}{sub}")
    } else {
        format!("{fs}/{sub}")
    }
}

impl Link {
    /// Parameters for rc `sync/bisync` (two-way).
    pub fn bisync_params(
        &self,
        resync: Option<Resync>,
        dry_run: bool,
        max_delete_override: Option<i64>,
    ) -> Value {
        let mut p = json!({
            "path1": self.local,
            "path2": self.cloud,
            "compare": self.caps.compare(),
            "conflictResolve": self.caps.conflict_resolve(),
            "conflictLoser": "num",
            "conflictSuffix": "sync-conflict-{DateOnly}",
            "backupDir1": self.local_archive,
            "backupDir2": self.cloud_archive,
            "maxDelete": max_delete_override.unwrap_or(self.max_delete_pct),
            "checkAccess": true,
            "checkFilename": ACCESS_MARKER,
            "resilient": true,
            "recover": true,
            "maxLock": "10m",
            "createEmptySrcDirs": true,
            "filtersFile": self.filters_file,
            "workdir": self.workdir,
            "dryRun": dry_run,
            // A global flag, not a bisync parameter (resolve.go:252), so it goes in _config.
            "_config": { "SuffixKeepExtension": true },
        });
        if !self.caps.hashes.is_empty() {
            p["slowHashSyncOnly"] = json!(true);
        }
        if let Some(r) = resync {
            p["resync"] = json!(true);
            p["resyncMode"] = json!(match r {
                Resync::Record if self.caps.modtime => "newer",
                Resync::Record => "path2",
                Resync::Other => "path1",
            });
        }
        p
    }

    /// Parameters for rc `sync/sync` (Copy only): never deletes without a backup; `--update` only
    /// where the cloud keeps real modtimes (else it would compare against upload time).
    pub fn copy_only_params(&self, dry_run: bool) -> Value {
        let mut cfg = json!({ "BackupDir": self.cloud_archive, "DryRun": dry_run });
        if self.caps.modtime {
            cfg["UpdateOlder"] = json!(true);
        }
        json!({
            "srcFs": self.local,
            "dstFs": self.cloud,
            "createEmptySrcDirs": true,
            "_config": cfg,
            "_filter": { "FilterRule": FILTER_LINES },
        })
    }
}

impl Link {
    /// `sync/copy` from a Copy only copy of record down to this folder, in its first run: brings
    /// down what is missing here, and (where the cloud keeps real modtimes) what is newer there;
    /// anything it replaces here goes to the local archive. Never deletes.
    pub fn copy_down_params(&self) -> Value {
        let mut cfg = json!({ "BackupDir": self.local_archive });
        if self.caps.modtime {
            cfg["UpdateOlder"] = json!(true);
        }
        json!({
            "srcFs": self.cloud,
            "dstFs": self.local,
            "createEmptySrcDirs": true,
            "_config": cfg,
            "_filter": { "FilterRule": FILTER_LINES },
        })
    }

    /// `sync/sync` making the cloud match this folder exactly (no `--update`), with the cloud's
    /// replaced or extra files moved to its archive. Used once, in the first run, for clouds that
    /// are not the record, after the folder already matches the record.
    pub fn copy_only_params_plain(&self, dry_run: bool) -> Value {
        json!({
            "srcFs": self.local,
            "dstFs": self.cloud,
            "createEmptySrcDirs": true,
            "_config": { "BackupDir": self.cloud_archive, "DryRun": dry_run },
            "_filter": { "FilterRule": FILTER_LINES },
        })
    }
}

/// Why a cloud cannot be a Shared-folder cloud at all, if it cannot.
pub fn refuse_reason(caps: &Caps) -> Option<&'static str> {
    if !caps.server_move_or_copy {
        return Some("This storage cannot move or copy files on its own side, so replaced files could not be kept in its archive.");
    }
    None
}

/// Read a remote's capabilities from the running rcd.
pub fn caps_at(rcd: &dyn crate::engine::RcApi, fs: &str) -> Result<Caps> {
    let v = rcd
        .rc_call("operations/fsinfo", json!({ "fs": fs }))
        .context("operations/fsinfo")?;
    Ok(Caps::from_fsinfo(&v))
}

/// Write the filters file bisync reads (it must be re-resynced when this changes, bisync.md).
pub fn write_filters(path: &std::path::Path) -> Result<()> {
    let mut s = String::new();
    for l in bisync_filter_lines() {
        s.push_str(&l);
        s.push('\n');
    }
    std::fs::write(path, s).with_context(|| format!("writing {}", path.display()))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn link(caps: Caps) -> Link {
        Link {
            local: "/home/u/Vault".into(),
            cloud: "cloud:Vault".into(),
            local_archive: "/home/u/Vault/.oortery/archive/2026-12-19_120000".into(),
            cloud_archive: "cloud:Vault/.oortery/archive/2026-12-19_120000".into(),
            filters_file: "/x/filters".into(),
            workdir: "/x/bisync".into(),
            max_delete_pct: 20,
            caps,
        }
    }

    #[test]
    fn fsinfo_is_read_into_capabilities() {
        let v = json!({"Hashes":["sha1"],"Precision":1_000_000_000i64,"Features":{"Move":true,"Copy":false}});
        assert_eq!(
            Caps::from_fsinfo(&v),
            Caps {
                hashes: vec!["sha1".into()],
                modtime: true,
                server_move_or_copy: true
            }
        );
        // ModTimeNotSupported (100 years in ns) and no move/copy.
        let none = json!({"Hashes":[],"Precision":3_153_600_000_000_000_000i64,"Features":{}});
        assert_eq!(Caps::from_fsinfo(&none), Caps::default());
    }

    #[test]
    fn compare_and_conflicts_follow_capabilities_only() {
        let full = Caps {
            hashes: vec!["sha1".into()],
            modtime: true,
            server_move_or_copy: true,
        };
        assert_eq!(full.compare(), "size,modtime,checksum");
        assert_eq!(full.conflict_resolve(), "newer");
        let bare = Caps {
            server_move_or_copy: true,
            ..Default::default()
        };
        assert_eq!(bare.compare(), "size");
        assert_eq!(bare.conflict_resolve(), "path1", "never rename both sides");
    }

    #[test]
    fn bisync_params_carry_the_safety_set_and_never_force() {
        let p = link(Caps {
            hashes: vec!["md5".into()],
            modtime: true,
            server_move_or_copy: true,
        })
        .bisync_params(None, false, None);
        for k in [
            "checkAccess",
            "resilient",
            "recover",
            "createEmptySrcDirs",
            "slowHashSyncOnly",
        ] {
            assert_eq!(p[k], true, "{k}");
        }
        assert_eq!(p["maxDelete"], 20);
        assert_eq!(p["maxLock"], "10m");
        assert_eq!(p["conflictLoser"], "num");
        assert_eq!(p["_config"]["SuffixKeepExtension"], true);
        assert!(p.get("force").is_none() && p.get("resync").is_none());
        assert!(
            p["path1"].as_str().unwrap().starts_with('/'),
            "Path1 is always the local folder"
        );
        // Allow raises maxDelete for one run, never sends force.
        let allowed = link(Caps::default()).bisync_params(None, false, Some(100));
        assert_eq!(allowed["maxDelete"], 100);
        assert!(allowed.get("force").is_none());
    }

    #[test]
    fn first_run_winners_follow_the_record_rule() {
        let with_mt = link(Caps {
            modtime: true,
            server_move_or_copy: true,
            ..Default::default()
        });
        let no_mt = link(Caps {
            server_move_or_copy: true,
            ..Default::default()
        });
        assert_eq!(
            with_mt.bisync_params(Some(Resync::Record), true, None)["resyncMode"],
            "newer"
        );
        assert_eq!(
            no_mt.bisync_params(Some(Resync::Record), true, None)["resyncMode"],
            "path2"
        );
        assert_eq!(
            with_mt.bisync_params(Some(Resync::Other), true, None)["resyncMode"],
            "path1"
        );
        assert_eq!(
            with_mt.bisync_params(Some(Resync::Other), true, None)["dryRun"],
            true
        );
    }

    #[test]
    fn bisync_lets_only_the_marker_out_of_oorterys_folder() {
        let l = bisync_filter_lines();
        assert_eq!(l[0], "+ /.oortery/oortery-check");
        assert!(l.contains(&"- /.oortery/**".to_string()));
        assert!(!FILTER_LINES.iter().any(|f| f.starts_with('+')));
        let p = link(Caps::default()).bisync_params(None, false, None);
        assert_eq!(p["checkFilename"], "oortery-check");
        assert_eq!(fs_join("c:", ".oortery"), "c:.oortery");
        assert_eq!(fs_join("c:Vault/", ".oortery"), "c:Vault/.oortery");
        assert_eq!(
            fs_join("/home/u/Vault", ".oortery"),
            "/home/u/Vault/.oortery"
        );
    }

    #[test]
    fn copy_only_uses_update_only_with_real_modtimes() {
        let with_mt = link(Caps {
            modtime: true,
            server_move_or_copy: true,
            ..Default::default()
        })
        .copy_only_params(false);
        assert_eq!(with_mt["_config"]["UpdateOlder"], true);
        assert!(with_mt["_config"]["BackupDir"]
            .as_str()
            .unwrap()
            .contains("/.oortery/archive/"));
        let no_mt = link(Caps {
            server_move_or_copy: true,
            ..Default::default()
        })
        .copy_only_params(false);
        assert!(no_mt["_config"].get("UpdateOlder").is_none());
    }

    #[test]
    fn a_remote_without_server_side_move_or_copy_is_refused() {
        assert!(refuse_reason(&Caps::default()).is_some());
        assert!(refuse_reason(&Caps {
            server_move_or_copy: true,
            ..Default::default()
        })
        .is_none());
    }
}
