# Shared folders

A shared folder is one folder kept the same on all your devices and in step with the clouds you
choose. Oortery does this with tools that already exist and are documented, and it keeps every
file in formats you can read without Oortery.

## How it works

- **Between devices:** Oortery's Syncthing engine shares the folder with the devices you pick.
  A folder that already has files joins as receive-only: it receives the shared files, lists what
  is only on it, and waits for you to decide. Nothing is overwritten on its own.
- **With the clouds:** one computer, the *updater*, keeps each cloud in step with rclone `bisync`
  (two-way), or with rclone `sync` for a cloud you set to *Copy only*. You can hand that job to
  any computer with "Let this computer update the clouds".
- **Copy of record:** the cloud you mark as the copy of record wins where versions differ on the
  first run. The other version is kept, not deleted.
- **Same rules for every cloud:** Oortery reads what rclone reports a storage can do (hashes,
  modification times, server-side move or copy) and chooses its settings from that alone.

## What is kept, and where

Everything Oortery writes for a folder lives in one hidden folder, `.oortery`, inside that folder, on
your computer and in each cloud. Nothing is placed beside your folder or anywhere else, with one
exception you see and choose on the first run: the daily snapshots (below).

| What | Where | How long |
|---|---|---|
| Files replaced or deleted in a cloud | `<cloud folder>/.oortery/archive/<YYYY-MM-DD_HHMMSS>/` | 30 days |
| Files replaced or deleted on this computer by a cloud run, or set aside on the first run | `<folder>/.oortery/archive/<YYYY-MM-DD_HHMMSS>/` | 30 days |
| Versions of files received from other devices | Syncthing's `.stversions` inside the folder (staggered) | 30 days |
| Daily snapshots (when turned on) | a restic repository at `.oortery/restic/<folder>-<8 hex>` at the top of the copy of record's storage, or at the top of its bucket on bucket storage. Kept apart from the folder so deleting the folder cannot take its history. If the copy of record is a whole bucket there is no place outside it, so they would sit in its `.oortery/restic`; the first run says so and leaves them off unless you turn them on. | 30 daily, then 52 weekly |

Every archive folder is a plain copy of the files, at the same paths they had. To bring one back,
copy it into place. A restic snapshot restores with stock `restic`, using the key on the recovery
sheet saved when the snapshots were set up.

## Files Oortery writes inside your folder

- `.oortery/updater.json` in each cloud folder: which computer updates that cloud.
  Plain JSON: `device_id`, `device_name`, `token`, `since` and `last_ok` (Unix seconds).
- `.oortery/oortery-check` on each side: an empty marker rclone `bisync` uses (`--check-access`,
  `--check-filename`) to make sure both sides are really reachable before it changes anything.
- `.oortery/archive/`: the dated archives above.
- `.stignore` in the folder: Oortery adds `*.partial` and `/.oortery` and keeps any lines you already
  have, so `.oortery` never travels between devices. Only the `.oortery` at the top of the folder is
  Oortery's: a `.oortery` folder of your own deeper inside is synced like any other file.
- bisync's own listings (rclone's documented format) live in Oortery's data folder,
  `~/.local/share/oortery/shared/<id>/`, not next to your data.

If the top of your folder already has a `.oortery` folder with your own files in it, Oortery stops
and asks you to rename it. Test builds before this layout wrote `.oortery-archive`, `.oortery-restic`
and `RCLONE_TEST` files; Oortery never deletes them, and you can remove them by hand.

## Safety

- A run that would delete more than 20% of the files stops before changing anything and asks.
- Before deleting anything because a cloud stopped listing it, Oortery looks the file up directly;
  if it is still there, the run waits instead.
- After every run, each uploaded file is looked up in the cloud under its exact name; a storage
  that hides or renames a file is caught and you are told.
- Conflicts (a file changed in two places) keep both versions: the newer keeps the name, the other
  gets `.sync-conflict-<date>N` before its extension, which Cryptomator recognises.
- Syncthing is paused on the updater while a cloud run is in progress and always resumed, also
  after a crash.

## Phone (Android)

Use a Syncthing app for Android (the community fork, Syncthing-Fork) and pair it with this
computer on the Peers page, then accept the shared folder on the phone. In Cryptomator for
Android, open the vault from that local folder (local storage), not from a cloud, so edits on the
phone travel through Syncthing like every other device.
