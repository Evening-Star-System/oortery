//! The local sync manifest: a small record of what Oortery last put on each destination.
//!
//! rclone decides what to transfer by asking the DESTINATION every run, and keeps no memory between
//! runs. A destination that cannot answer well (Internxt: no hashes, cannot set modtimes) then makes
//! rclone re-upload everything. Every serious sync app keeps a local record instead and compares the
//! current local file against THAT. This is ours: one table, keyed by `(destination, path)`, holding
//! the local size and whole-second mtime at the moment of the last successful upload.
//!
//! It is a rebuildable CACHE, not user config: it lives under `$XDG_DATA_HOME/oortery`, a corrupt
//! file is moved aside and rebuilt (never a crash, never a re-upload storm, because the planner
//! re-adopts what is already on the remote), and losing it costs one metadata listing.
//!
//! `trust` grades how sure we are, honestly (see `Trust`). `content_hash` is reserved for the v2
//! hash tier and is always NULL in v1, so that tier needs no migration.

use anyhow::{Context, Result};
use rusqlite::{params, Connection, OpenFlags};
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};

/// How sure we are that the destination holds this file's current bytes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Trust {
    /// Oortery itself streamed these bytes and the transfer succeeded.
    Uploaded,
    /// A same-size file was already at that path when we first met this destination, so we adopted
    /// it WITHOUT re-uploading. Not yet confirmed by us; never presented as "backed up".
    Present,
    /// Content confirmed by hash (v2 tier). Not produced in v1.
    Verified,
}

impl Trust {
    fn to_i64(self) -> i64 {
        match self {
            Trust::Uploaded => 0,
            Trust::Present => 1,
            Trust::Verified => 2,
        }
    }

    fn from_i64(v: i64) -> Trust {
        match v {
            1 => Trust::Present,
            2 => Trust::Verified,
            _ => Trust::Uploaded,
        }
    }
}

/// One manifest row.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Entry {
    pub size: u64,
    pub mtime_s: i64,
    pub trust: Trust,
}

/// A row to write: the local file's identity at plan time, and how we came to trust it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Stamp {
    pub path: String,
    pub size: u64,
    pub mtime_s: i64,
    pub trust: Trust,
}

const SCHEMA: &str = "
CREATE TABLE IF NOT EXISTS entries (
    dst          TEXT    NOT NULL,
    path         TEXT    NOT NULL,
    size         INTEGER NOT NULL,
    mtime_s      INTEGER NOT NULL,
    trust        INTEGER NOT NULL,
    content_hash BLOB,
    uploaded_at  INTEGER NOT NULL,
    last_seen    INTEGER NOT NULL,
    PRIMARY KEY (dst, path)
) WITHOUT ROWID;
CREATE TABLE IF NOT EXISTS destinations (
    dst            TEXT PRIMARY KEY NOT NULL,
    last_reconcile INTEGER
);
";

/// Where the manifest lives: `$XDG_DATA_HOME/oortery/manifest.db` (or `~/.local/share/oortery`).
pub fn default_path() -> Result<PathBuf> {
    let base = std::env::var_os("XDG_DATA_HOME")
        .map(PathBuf::from)
        .filter(|p| !p.as_os_str().is_empty())
        .or_else(|| crate::jobs::home_dir().map(|h| h.join(".local").join("share")))
        .context("no XDG_DATA_HOME or HOME to locate the data dir")?;
    Ok(base.join("oortery").join("manifest.db"))
}

/// An open manifest. Cheap to open; open one per operation rather than sharing across threads.
pub struct Manifest {
    conn: Connection,
}

impl Manifest {
    /// Open the manifest at its default location.
    pub fn open_default() -> Result<Manifest> {
        Manifest::open(&default_path()?)
    }

    /// Open (creating if needed) the manifest at `path`. A file that is not a usable database is
    /// moved aside to `manifest.db.corrupt-<unix>` and a fresh one is started: this is a cache, and
    /// the planner rebuilds it from one remote listing.
    pub fn open(path: &Path) -> Result<Manifest> {
        if let Some(dir) = path.parent() {
            std::fs::create_dir_all(dir).with_context(|| format!("creating {}", dir.display()))?;
        }
        match Manifest::try_open(path) {
            Ok(m) => Ok(m),
            Err(first) => {
                let aside = path.with_extension(format!("db.corrupt-{}", crate::jobs::now_unix()));
                std::fs::rename(path, &aside).with_context(|| {
                    format!("manifest unusable ({first:#}) and could not be moved aside")
                })?;
                for ext in ["db-wal", "db-shm"] {
                    let _ = std::fs::remove_file(path.with_extension(ext));
                }
                Manifest::try_open(path).context("starting a fresh manifest")
            }
        }
    }

    fn try_open(path: &Path) -> Result<Manifest> {
        let conn = Connection::open_with_flags(
            path,
            OpenFlags::SQLITE_OPEN_READ_WRITE
                | OpenFlags::SQLITE_OPEN_CREATE
                | OpenFlags::SQLITE_OPEN_NO_MUTEX,
        )?;
        conn.busy_timeout(std::time::Duration::from_secs(10))?;
        // WAL lets a planner read while another run commits; a crash mid-write cannot tear rows.
        conn.query_row("PRAGMA journal_mode=WAL", [], |_| Ok(()))?;
        conn.execute_batch(SCHEMA)?;
        // Touch the table so a garbage file fails HERE (and is moved aside), not mid-run.
        conn.query_row("SELECT count(*) FROM entries", [], |r| r.get::<_, i64>(0))?;
        Ok(Manifest { conn })
    }

    /// Every row for destination `dst`, by path.
    pub fn entries(&self, dst: &str) -> Result<HashMap<String, Entry>> {
        let mut stmt = self
            .conn
            .prepare_cached("SELECT path, size, mtime_s, trust FROM entries WHERE dst = ?1")?;
        let rows = stmt.query_map(params![dst], |r| {
            Ok((
                r.get::<_, String>(0)?,
                Entry {
                    size: r.get::<_, i64>(1)?.max(0) as u64,
                    mtime_s: r.get(2)?,
                    trust: Trust::from_i64(r.get(3)?),
                },
            ))
        })?;
        let mut out = HashMap::new();
        for row in rows {
            let (path, entry) = row?;
            out.insert(path, entry);
        }
        Ok(out)
    }

    /// Write (insert or replace) rows for `dst`, all in one transaction.
    pub fn stamp(&mut self, dst: &str, stamps: &[Stamp], now: i64) -> Result<()> {
        if stamps.is_empty() {
            return Ok(());
        }
        let tx = self.conn.transaction()?;
        {
            let mut stmt = tx.prepare_cached(
                "INSERT OR REPLACE INTO entries
                 (dst, path, size, mtime_s, trust, content_hash, uploaded_at, last_seen)
                 VALUES (?1, ?2, ?3, ?4, ?5, NULL, ?6, ?6)",
            )?;
            for s in stamps {
                stmt.execute(params![
                    dst,
                    s.path,
                    s.size as i64,
                    s.mtime_s,
                    s.trust.to_i64(),
                    now
                ])?;
            }
        }
        tx.commit()?;
        Ok(())
    }

    /// Delete the given rows for `dst` (healed by reconcile, or evicted), in one transaction.
    pub fn remove(&mut self, dst: &str, paths: &[String]) -> Result<()> {
        if paths.is_empty() {
            return Ok(());
        }
        let tx = self.conn.transaction()?;
        {
            let mut stmt = tx.prepare_cached("DELETE FROM entries WHERE dst = ?1 AND path = ?2")?;
            for p in paths {
                stmt.execute(params![dst, p])?;
            }
        }
        tx.commit()?;
        Ok(())
    }

    /// Forget everything about `dst` (its rows and its reconcile time).
    pub fn forget(&mut self, dst: &str) -> Result<()> {
        let tx = self.conn.transaction()?;
        tx.execute("DELETE FROM entries WHERE dst = ?1", params![dst])?;
        tx.execute("DELETE FROM destinations WHERE dst = ?1", params![dst])?;
        tx.commit()?;
        Ok(())
    }

    /// When `dst` was last checked against a real remote listing, if ever.
    pub fn last_reconcile(&self, dst: &str) -> Result<Option<i64>> {
        let mut stmt = self
            .conn
            .prepare_cached("SELECT last_reconcile FROM destinations WHERE dst = ?1")?;
        let mut rows = stmt.query(params![dst])?;
        match rows.next()? {
            Some(r) => Ok(r.get::<_, Option<i64>>(0)?),
            None => Ok(None),
        }
    }

    /// Record that `dst` was just checked against a real remote listing.
    pub fn set_reconciled(&mut self, dst: &str, now: i64) -> Result<()> {
        self.conn.execute(
            "INSERT INTO destinations (dst, last_reconcile) VALUES (?1, ?2)
             ON CONFLICT(dst) DO UPDATE SET last_reconcile = excluded.last_reconcile",
            params![dst, now],
        )?;
        Ok(())
    }

    /// How many rows for `dst` are only `Present` (adopted, not yet moved or verified by us).
    pub fn present_count(&self, dst: &str) -> Result<usize> {
        let n: i64 = self.conn.query_row(
            "SELECT count(*) FROM entries WHERE dst = ?1 AND trust = ?2",
            params![dst, Trust::Present.to_i64()],
            |r| r.get(0),
        )?;
        Ok(n.max(0) as usize)
    }

    /// The set of paths recorded for `dst`.
    pub fn paths(&self, dst: &str) -> Result<HashSet<String>> {
        Ok(self.entries(dst)?.into_keys().collect())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn stamp(path: &str, size: u64, mtime_s: i64, trust: Trust) -> Stamp {
        Stamp {
            path: path.into(),
            size,
            mtime_s,
            trust,
        }
    }

    fn tmp(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "oortery-manifest-{name}-{}-{}",
            std::process::id(),
            crate::jobs::now_unix()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        dir.join("manifest.db")
    }

    #[test]
    fn stamps_read_back_per_destination() {
        let path = tmp("roundtrip");
        let mut m = Manifest::open(&path).unwrap();
        m.stamp(
            "r:a",
            &[
                stamp("x.txt", 4, 100, Trust::Uploaded),
                stamp("d/y.txt", 9, 200, Trust::Present),
            ],
            1,
        )
        .unwrap();
        m.stamp("r:b", &[stamp("x.txt", 1, 1, Trust::Uploaded)], 1)
            .unwrap();
        let a = m.entries("r:a").unwrap();
        assert_eq!(a.len(), 2);
        assert_eq!(
            a["d/y.txt"],
            Entry {
                size: 9,
                mtime_s: 200,
                trust: Trust::Present
            }
        );
        assert_eq!(m.present_count("r:a").unwrap(), 1);
        assert_eq!(m.entries("r:b").unwrap().len(), 1);

        // Re-stamping replaces, and remove/forget are scoped to one destination.
        m.stamp("r:a", &[stamp("d/y.txt", 9, 300, Trust::Uploaded)], 2)
            .unwrap();
        assert_eq!(m.entries("r:a").unwrap()["d/y.txt"].trust, Trust::Uploaded);
        m.remove("r:a", &["x.txt".to_string()]).unwrap();
        assert_eq!(m.paths("r:a").unwrap().len(), 1);
        m.forget("r:a").unwrap();
        assert!(m.entries("r:a").unwrap().is_empty());
        assert_eq!(m.entries("r:b").unwrap().len(), 1);
    }

    #[test]
    fn reconcile_time_is_recorded() {
        let path = tmp("reconcile");
        let mut m = Manifest::open(&path).unwrap();
        assert_eq!(m.last_reconcile("r:a").unwrap(), None);
        m.set_reconciled("r:a", 10).unwrap();
        m.set_reconciled("r:a", 20).unwrap();
        assert_eq!(m.last_reconcile("r:a").unwrap(), Some(20));
    }

    #[test]
    fn corrupt_manifest_is_moved_aside_and_rebuilt() {
        let path = tmp("corrupt");
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, b"this is not a sqlite database, not even close....").unwrap();
        let mut m = Manifest::open(&path).expect("a corrupt cache must not fail the open");
        assert!(m.entries("r:a").unwrap().is_empty());
        m.stamp("r:a", &[stamp("x", 1, 1, Trust::Uploaded)], 1)
            .unwrap();
        let aside = std::fs::read_dir(path.parent().unwrap())
            .unwrap()
            .filter_map(|e| e.ok())
            .any(|e| e.file_name().to_string_lossy().contains("corrupt-"));
        assert!(aside, "the bad file is kept aside, not deleted");
    }
}
