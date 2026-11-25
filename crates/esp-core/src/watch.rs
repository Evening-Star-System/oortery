//! Live-sync filesystem watcher: watch each Live job's local source and emit a debounced "this job
//! changed" signal, so the caller can push the change to the destination.
//!
//! Engine-agnostic and UI-free: it only emits job ids over a plain `std::sync::mpsc` channel; it
//! never runs a sync itself (the UI owns the engine and the glib wiring). Poll the receiver from a
//! UI timer with `try_recv`. Dropping the returned `LiveWatcher` stops watching and ends the thread.
//!
//! Debounce: a burst of edits (an editor saving a temp file then renaming, a copy of many files)
//! is coalesced into one emission once a quiet window has passed with no new event, with a max-wait
//! cap so a continuously-edited source still syncs within a bounded time. We do not inspect event
//! kinds: any change settles into one trigger, and the ensuing sync only transfers real differences.

use anyhow::{Context, Result};
use notify::{Event, RecommendedWatcher, RecursiveMode, Watcher};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender};
use std::sync::Arc;
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

/// Emit once no new event has arrived for this long (the common case: one emission a few seconds
/// after you stop saving).
pub const DEFAULT_QUIET: Duration = Duration::from_secs(3);
/// Never hold a pending change longer than this, even under constant edits.
pub const DEFAULT_MAX_WAIT: Duration = Duration::from_secs(30);

/// A running set of watches. Keep it alive for as long as you want the watching to continue;
/// dropping it stops every watch and ends the debounce thread.
pub struct LiveWatcher {
    // Held only to keep the OS watches alive.
    _watcher: RecommendedWatcher,
    // Explicit shutdown: we do not rely on the notify watcher dropping its event-handler (and thus
    // the raw channel) promptly, which is not guaranteed and deadlocked the join in testing. We flag
    // stop, and the debounce loop (which wakes at least every 500ms) sees it and exits.
    stop: Arc<AtomicBool>,
    handle: Option<JoinHandle<()>>,
}

impl Drop for LiveWatcher {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(h) = self.handle.take() {
            let _ = h.join();
        }
    }
}

/// Start watching each `(job_id, source_dir)` recursively. Returns the watcher (keep it alive) and a
/// receiver that yields a job id each time that job's source has settled after one or more changes.
/// Jobs whose source does not exist or cannot be watched are skipped (not an error). Default timings
/// are [`DEFAULT_QUIET`] / [`DEFAULT_MAX_WAIT`]; see [`start_with`] to override (used by tests).
pub fn start(jobs: Vec<(String, PathBuf)>) -> Result<(LiveWatcher, Receiver<String>)> {
    start_with(jobs, DEFAULT_QUIET, DEFAULT_MAX_WAIT)
}

/// [`start`] with explicit debounce timings.
pub fn start_with(
    jobs: Vec<(String, PathBuf)>,
    quiet: Duration,
    max_wait: Duration,
) -> Result<(LiveWatcher, Receiver<String>)> {
    let (raw_tx, raw_rx) = mpsc::channel::<PathBuf>();
    let mut watcher = notify::recommended_watcher(move |res: notify::Result<Event>| {
        if let Ok(ev) = res {
            for p in ev.paths {
                let _ = raw_tx.send(p);
            }
        }
    })
    .context("creating the filesystem watcher")?;

    // Watch each source. Canonicalize so event paths (absolute, symlink-resolved) match our roots.
    let mut roots: Vec<(String, PathBuf)> = Vec::new();
    for (id, dir) in jobs {
        let canon = std::fs::canonicalize(&dir).unwrap_or(dir);
        if watcher.watch(&canon, RecursiveMode::Recursive).is_ok() {
            roots.push((id, canon));
        }
    }

    let (out_tx, out_rx) = mpsc::channel::<String>();
    let stop = Arc::new(AtomicBool::new(false));
    let stop_t = stop.clone();
    let handle =
        std::thread::spawn(move || debounce_loop(raw_rx, out_tx, roots, quiet, max_wait, stop_t));
    Ok((
        LiveWatcher {
            _watcher: watcher,
            stop,
            handle: Some(handle),
        },
        out_rx,
    ))
}

/// The job whose watched source is an ancestor of `path`.
fn job_for<'a>(path: &Path, roots: &'a [(String, PathBuf)]) -> Option<&'a str> {
    roots
        .iter()
        .find(|(_, root)| path.starts_with(root))
        .map(|(id, _)| id.as_str())
}

fn debounce_loop(
    raw_rx: Receiver<PathBuf>,
    out_tx: Sender<String>,
    roots: Vec<(String, PathBuf)>,
    quiet: Duration,
    max_wait: Duration,
    stop: Arc<AtomicBool>,
) {
    // job id -> (first event in this burst, most recent event).
    let mut pending: HashMap<String, (Instant, Instant)> = HashMap::new();
    loop {
        if stop.load(Ordering::Relaxed) {
            return;
        }
        // Wake often enough to flush near the quiet boundary when something is pending, and at least
        // every 500ms when idle so a stop request is seen promptly (bounds the Drop join).
        let wait = if pending.is_empty() {
            Duration::from_millis(500)
        } else {
            Duration::from_millis(100)
        };
        match raw_rx.recv_timeout(wait) {
            Ok(path) => {
                if let Some(id) = job_for(&path, &roots) {
                    let now = Instant::now();
                    pending
                        .entry(id.to_string())
                        .and_modify(|(_, last)| *last = now)
                        .or_insert((now, now));
                }
            }
            Err(RecvTimeoutError::Timeout) => {}
            Err(RecvTimeoutError::Disconnected) => break,
        }
        let now = Instant::now();
        let ready: Vec<String> = pending
            .iter()
            .filter(|(_, (first, last))| {
                now.duration_since(*last) >= quiet || now.duration_since(*first) >= max_wait
            })
            .map(|(id, _)| id.clone())
            .collect();
        for id in ready {
            pending.remove(&id);
            if out_tx.send(id).is_err() {
                return; // receiver gone; nothing more to do
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tmp(tag: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("esp-watch-{}-{tag}", std::process::id()));
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    #[test]
    fn single_change_emits_the_job_once() {
        let dir = tmp("single");
        let (w, rx) = match start_with(
            vec![("job1".into(), dir.clone())],
            Duration::from_millis(250),
            Duration::from_secs(2),
        ) {
            Ok(v) => v,
            Err(e) => {
                eprintln!("watcher unavailable ({e}); skipping");
                return;
            }
        };
        std::fs::write(dir.join("a.txt"), b"hello").unwrap();
        let got = rx
            .recv_timeout(Duration::from_secs(3))
            .expect("expected one debounced event");
        assert_eq!(got, "job1");
        drop(w);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn rapid_changes_coalesce_to_one() {
        let dir = tmp("burst");
        let (w, rx) = match start_with(
            vec![("job1".into(), dir.clone())],
            Duration::from_millis(300),
            Duration::from_secs(5),
        ) {
            Ok(v) => v,
            Err(e) => {
                eprintln!("watcher unavailable ({e}); skipping");
                return;
            }
        };
        // Several writes well inside the quiet window should settle into ONE emission.
        for i in 0..5 {
            std::fs::write(dir.join(format!("f{i}.txt")), b"y").unwrap();
        }
        let first = rx
            .recv_timeout(Duration::from_secs(3))
            .expect("expected a coalesced event");
        assert_eq!(first, "job1");
        // No second emission for the same burst within another quiet window.
        let second = rx.recv_timeout(Duration::from_millis(900));
        assert!(
            second.is_err(),
            "burst should coalesce to one, got {second:?}"
        );
        drop(w);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
