# Change Log: [PROJECT_NAME]
<!-- Entries are newest-first. Format: 2006-01-02 15:04 What changed. Which files. Any version bump.
     This file is committed to the repo. Keep entries factual and project-focused.
     No process, tool, or session references. -->

---

2026-12-19 Shared folders: one folder kept the same on every device through the bundled Syncthing
engine and in step with every chosen cloud through rclone bisync, run by one computer at a time
(handover with one click). A folder that already has files joins without publishing or reverting
anything until you choose. The first run shows a preview from rclone's own check, keeps the copy
of record's newer versions, never revives files a stale cloud still holds, and keeps every losing
version in a dated archive. Conflicts keep both versions with Cryptomator-readable names. Large
deletes stop and ask; cloud-side deletes and uploaded names are confirmed by direct lookup; a
stuck run stops after 15 minutes and Syncthing is always resumed. Archives are cleared after 30
days; optional daily restic snapshots keep 30 daily and 52 weekly. Backups can now carry restic
retention (applied only after a verified snapshot). Mirror jobs now keep what they replace or
delete in a dated archive, refuse an empty cloud source, and are refused when they overlap a
shared folder. Settings come only from what rclone reports a storage can do, never from which
provider it is. Formats are documented in docs/shared-folders.md. Files:
crates/esp-core/src/st_rest.rs (new), shared.rs (new), cloudlink.rs (new), linkguard.rs (new),
updater.rs (new), firstrun.rs (new), sharedcfg.rs (new), p2p.rs, engine.rs, jobs.rs, backups.rs,
lib.rs, dashboard.rs, portable.rs, crates/esp-core/tests/cloudlink_rclone.rs (new),
crates/esp-core/tests/updater_both_engines.rs (new), crates/esp-core/tests/s3_backend.rs,
crates/esp/src/shared.rs (new), crates/esp/src/main.rs, crates/esp/src/backups.rs,
docs/shared-folders.md (new), Cargo.lock (ureq 2.12 added).

2026-12-19 Bundled rclone 1.76.0 -> 1.76.1. Fixes Internxt files of 256 MiB or more that already exist in
the cloud: they were uploaded in full, refused with "File already exists (status 409)" and retried every
5 minutes forever; 1.76.1 replaces the cloud file instead. Also brings the Go 1.27.4/1.27.5 security fixes
and rclone's tighter rc rules (Oortery's loopback, authenticated rc is unaffected). No Oortery code change.

2026-12-18 Never lose a file: Unmount, Remove and Quit now ask rclone what is still uploading before
they act. Unmount names what is waiting and offers to wait, to disconnect anyway (the files stay saved
and start over next time), or to cancel. Remove never deletes a connection while uploads wait for it: it
can finish them without opening the folder, and a remote that cannot be opened at all can be removed
while anything unsent stays where rclone keeps it. A folder still held open is not removed. Uploads left
unsent by an earlier session are found and finished after start, one remote at a time. The upload cache
moves to Oortery's own folder (~/.local/share/oortery/rclone-cache) at a clean quit once nothing is
waiting anywhere; until then Diagnostics says what holds it. rclone's own log is kept, rotated by rclone,
and included in Diagnostics with secrets removed. A cloud folder is never mounted without its upload
cache when its settings cannot be read. Backups read restic's own exit codes: a backup that could not
read some files keeps its snapshot and says which files, instead of failing. Password and recovery files
are private from the moment they are written, and a recovery sheet never overwrites another. Scheduled
syncs and backups that fail while the window is hidden raise a desktop notification, and a sync whose
engine stopped is no longer shown as running. Files: crates/esp-core/src/cachedir.rs (new),
crates/esp-core/src/ledger.rs (new), crates/esp-core/src/rclonelog.rs (new),
crates/esp-core/src/session.rs (new), crates/esp-core/src/engine.rs, crates/esp-core/src/pending.rs,
crates/esp-core/src/tuning.rs, crates/esp-core/src/diag.rs, crates/esp-core/src/backups.rs,
crates/esp-core/src/runlog.rs, crates/esp-core/src/lib.rs, crates/esp-core/tests/serve_check.rs (new),
crates/esp-core/tests/mount_quit.rs, crates/esp-core/tests/s3_backend.rs, crates/esp/src/notify.rs (new),
crates/esp/src/mounts.rs, crates/esp/src/quit.rs, crates/esp/src/main.rs, crates/esp/src/activity.rs,
crates/esp/src/add_remote.rs, crates/esp/src/diagnostics.rs, crates/esp/src/syncs.rs,
crates/esp/src/backups.rs.

2026-12-17 Status at a glance: the tray menu now opens with two status lines (for example "Uploading
11 files to Internxt, 5%" and "1.2 GB of 23.5 GB sent", or "All caught up"), also shown as its tooltip,
above Open and Quit. Activity shows the same lines above the list, an overall bar for files saved into
mounted folders, and a percentage beside each file. The overall percentage covers only mounted-folder
uploads (the only batch whose full size is known), never reads 100% while a file is still going, does
not count a failed check or an unmounted folder as progress, and counts a file waiting to retry as
nothing sent. Syncs to Internxt now show bytes really sent rather than bytes read ahead. Files:
crates/esp-core/src/glance.rs (new), crates/esp-core/src/engine.rs, crates/esp-core/src/lib.rs,
crates/esp-core/tests/mount_quit.rs, crates/esp/src/activity.rs, crates/esp/src/tray.rs,
crates/esp/src/main.rs.

2026-12-16 Mounts: quitting no longer throws away files still uploading from a mounted folder. Quit,
the tray's Quit and the close button first check what each mount still has to upload (and what is still
being copied in); if anything is pending, the user chooses Finish in Background (Oortery hides and closes
itself once everything is up) or Quit Now, told that unfinished uploads otherwise start over. A check
that fails is reported, never read as "nothing pending". The engine now stops gracefully so mounts
unmount, and a mount held open by a file manager is detached, ending the stale mounts found at every
start. A sync that fails to start no longer stops the engine and its mounts. Activity shows mount
uploads as uploads, a "more waiting" row per mount, and on Internxt the bytes actually sent instead of a
counter that runs 120 MB ahead. Uploads resumed at launch are announced. Logout is held while uploads
are pending. Files: crates/esp-core/src/engine.rs, crates/esp-core/src/pending.rs (new),
crates/esp-core/src/tuning.rs, crates/esp-core/src/lib.rs, crates/esp-core/tests/mount_quit.rs (new),
crates/esp/src/quit.rs (new), crates/esp/src/main.rs, crates/esp/src/activity.rs,
crates/esp/src/mounts.rs, crates/esp/src/syncs.rs, crates/esp/src/tray.rs.

2026-12-16 Proton: Oortery no longer stores Proton's retired macOS client version as the Proton
app_version (Proton began refusing it with Code=5003, breaking every Proton remote); rclone now sends
its own compliant version. On launch, any Proton remote holding that exact old value is repaired before
anything connects. Edit now stores long passwords and keys correctly obscured, can clear a setting back
to its default, and no longer rewrites unchanged values. Clearer messages for Proton's version refusal,
and PikPak CAPTCHA or Drive 403 errors are no longer misdirected. Files: crates/esp-core/src/heal.rs,
crates/esp-core/src/lib.rs, crates/esp/src/add_remote.rs, crates/esp/src/main.rs,
crates/esp-core/tests/edit_remote.rs.

2026-12-15 Smart sync: syncs from a local folder (Copy mode) now keep a local manifest of what was
uploaded and send only new or changed files, compared by size and modification time against that
record instead of asking the destination. First sync of a library already in the cloud adopts the
files there without re-uploading them; a daily check (and "Re-check destination" in each sync's menu)
re-sends anything missing or truncated on the destination. Mirror syncs and cloud-to-local syncs keep
the previous behaviour. Files: crates/esp-core/src/manifest.rs, crates/esp-core/src/smart.rs,
crates/esp-core/src/engine.rs, crates/esp/src/syncs.rs, crates/esp-core/tests/smart_rclone.rs.

