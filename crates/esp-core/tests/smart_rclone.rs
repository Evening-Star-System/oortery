//! Smart sync against a real `rclone rcd`, local folder to local folder: counts what rclone actually
//! transfers on each run. Skips (passes) when rclone is not installed.

use esp_core::engine::Rcd;
use esp_core::jobs::{Endpoint, Job, Schedule, SyncMode};
use esp_core::manifest::Manifest;
use esp_core::smart::{self, Plan, Prepared};
use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

fn have_rclone() -> bool {
    std::process::Command::new("rclone")
        .arg("version")
        .output()
        .map(|o| o.status.success())
        .unwrap_or(false)
}

struct Env {
    root: PathBuf,
    src: PathBuf,
    dst: PathBuf,
    rcd: Rcd,
    manifest: Manifest,
    job: Job,
    seq: u32,
}

impl Env {
    fn new() -> Env {
        let root = std::env::temp_dir().join(format!("oortery-smart-it-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let (src, dst) = (root.join("src"), root.join("dst"));
        std::fs::create_dir_all(src.join("photos/2026")).unwrap();
        for i in 0..20 {
            std::fs::write(
                src.join(format!("photos/2026/img{i:02}.jpg")),
                vec![b'x'; 1000 + i],
            )
            .unwrap();
        }
        std::fs::write(src.join("#notes.txt"), b"comment-looking name").unwrap();
        std::fs::write(src.join(" leading space.txt"), b"space").unwrap();
        let manifest = Manifest::open(&root.join("data/manifest.db")).unwrap();
        let job = Job {
            id: "it".into(),
            name: "it".into(),
            src: Endpoint::local(src.to_string_lossy()),
            dst: Endpoint::local(dst.to_string_lossy()),
            mode: SyncMode::Copy,
            schedule: Schedule::default(),
            last_run: None,
            at: None,
        };
        Env {
            root,
            src,
            dst,
            rcd: Rcd::start().unwrap(),
            manifest,
            job,
            seq: 0,
        }
    }

    fn plan(&mut self, force: bool) -> Plan {
        let (port, fs) = (self.rcd.port(), self.job.dst.fs());
        let lists = self.root.join("data/lists");
        match smart::prepare_with(
            &mut self.manifest,
            &self.job,
            &lists,
            "it",
            force,
            esp_core::jobs::now_unix(),
            || smart::list_remote(port, &fs),
        ) {
            Prepared::Smart(p) => p,
            Prepared::Passthrough(why) => panic!("passthrough: {why}"),
        }
    }

    /// Plan, run rclone on exactly the plan, commit. Returns (plan, files rclone transferred).
    fn run(&mut self, force: bool) -> (Plan, i64) {
        let plan = self.plan(force);
        if plan.is_noop() {
            smart::commit_with(&mut self.manifest, &plan, true, &HashSet::new(), 0).unwrap();
            return (plan, 0);
        }
        self.seq += 1;
        let group = format!("it/{}", self.seq);
        let id = self
            .rcd
            .start_job_planned(&self.job, &group, Some(&plan))
            .unwrap();
        let deadline = Instant::now() + Duration::from_secs(60);
        let st = loop {
            let st = self.rcd.job_status(id).unwrap();
            if st.finished {
                break st;
            }
            assert!(Instant::now() < deadline, "rclone job timed out");
            std::thread::sleep(Duration::from_millis(100));
        };
        assert!(st.success, "rclone failed: {}", st.error);
        let moved = self.rcd.job_stats(&group).transfers;
        smart::commit_with(
            &mut self.manifest,
            &plan,
            true,
            &HashSet::new(),
            esp_core::jobs::now_unix(),
        )
        .unwrap();
        (plan, moved)
    }
}

fn set_mtime(p: &Path, secs: u64) {
    std::fs::File::options()
        .write(true)
        .open(p)
        .unwrap()
        .set_modified(std::time::UNIX_EPOCH + Duration::from_secs(secs))
        .unwrap();
}

#[test]
fn smart_sync_moves_only_what_changed() {
    if !have_rclone() {
        eprintln!("rclone not installed; skipping");
        return;
    }
    let mut env = Env::new();

    // 1. First run: everything goes, including names a plain files-from would mangle.
    let (p, moved) = env.run(false);
    assert_eq!((p.upload.len(), moved), (22, 22));
    assert!(env.dst.join("#notes.txt").exists() && env.dst.join(" leading space.txt").exists());

    // 2. Re-run with no changes: nothing planned, rclone never started.
    let (p, moved) = env.run(false);
    assert_eq!((p.upload.len(), moved, p.unchanged), (0, 0, 22));

    // 3. A same-size edit (the case size-only comparison silently misses): exactly one transfer,
    //    and the destination really has the new bytes.
    let f = env.src.join("photos/2026/img03.jpg");
    std::fs::write(&f, vec![b'Y'; 1003]).unwrap();
    set_mtime(&f, 2_000_000_000);
    let (p, moved) = env.run(false);
    assert_eq!((p.upload.len(), moved), (1, 1));
    assert_eq!(
        std::fs::read(env.dst.join("photos/2026/img03.jpg")).unwrap(),
        vec![b'Y'; 1003]
    );

    // 4. A file deleted on the destination behind our back: Re-check finds and re-sends exactly it.
    std::fs::remove_file(env.dst.join("photos/2026/img07.jpg")).unwrap();
    let (p, moved) = env.run(true);
    assert_eq!((p.upload.len(), p.healed, moved), (1, 1, 1));
    assert!(env.dst.join("photos/2026/img07.jpg").exists());

    // 5. Manifest lost: cold start adopts the existing library, zero bytes moved, nothing claimed
    //    as uploaded by us.
    let mut m = Manifest::open(&env.root.join("data/manifest.db")).unwrap();
    m.forget(&env.job.dst.fs()).unwrap();
    let (p, moved) = env.run(false);
    assert_eq!(
        (p.upload.len(), moved, p.adopted, p.present),
        (0, 0, 22, 22)
    );

    let _ = std::fs::remove_dir_all(&env.root);
}
