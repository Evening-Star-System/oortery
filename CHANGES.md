# Change Log: [PROJECT_NAME]
<!-- Entries are newest-first. Format: 2006-01-02 15:04 What changed. Which files. Any version bump.
     This file is committed to the repo. Keep entries factual and project-focused.
     No process, tool, or session references. -->

---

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

