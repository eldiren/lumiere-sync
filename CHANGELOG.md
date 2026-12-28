# Changelog

Notable changes to Lumiere Sync.

## [1.0.2] - 2026-12-28

### Added

- **Browse together offers to create a missing folder.** When the other side has no folder of the
  same name, the app asks whether to create it there. Cancel switches browsing together off, as before.
- **Reveal in Finder** (File Explorer on Windows, the file manager on Linux) in the right-click menu
  of the file list, and on Ctrl+Shift+R (Cmd+Shift+R on macOS), for files on this computer.

### Fixed

- A folder of this computer that was also saved as a remote could be copied or moved into itself, and a
  sync job accepted two such folders that overlap. Both are refused again. This was broken in 1.0.1.
- Browsing together could lose its place when folders were opened faster than the other side was read.

## [1.0.1] - 2026-12-22

### Added

- **View / Edit for files on a remote,** in the right-click menu of the file list and on F4. The
  file is fetched and opens in its own program. After each save the app asks whether to upload it.
  - The question warns first if the copy on the remote changed in the meantime.
  - "Finish editing" stops watching the file after the upload.
  - The app asks before it opens a program or script, or fetches a file over 256 MiB.
  - Changes that were not uploaded stay on this computer; copies left alone for a week are removed.
- The version is shown in the navigation list, under "About". Choosing it opens the About dialog.

### Fixed

- A folder of this computer saved as a remote was taken for the same place as the computer itself.
  Copies between the two failed with a wrong path.
- On Linux the taskbar showed no icon for the app's windows and did not group them.

## [1.0.0] - 2026-12-21

The first release.

### Added

- **Desktop app** with pages for files, queue, downloads, sync, remotes, settings and the log.
  - Two file panes with tabs, name filter, search, batch rename, preview, side-by-side comparison
    and browsing both sides together.
  - Queue with reordering (keys, buttons or drag), pause, resume, speed limits and a detail view
    for each transfer.
  - Light and dark appearance that follows the system, or is set by hand; a high-contrast option.
  - Full keyboard use and names for screen readers.
  - Tray icon (Windows and macOS), system notifications and a check for new versions that can be
    switched off.
  - About dialog with the licence, third-party notices and a link to the source.
- **`lsync` command line:** copy, move, delete, list, share, download, sync, queue, remotes and
  settings, with `--json` output and stable exit codes.
- **Storage:** local disks, SFTP, FTP and FTPS, S3 and compatible storage, Storj through an access
  grant or the S3 gateway, and HTTP(S). Passwords are kept in the system keychain.
- **Transfers** in segments over several connections, with resume after an interruption or crash,
  verification, retries and speed limits.
- **Renames and moves on every kind of storage,** including object storage, with resume and roll
  back.
- **Downloads** with expired-link renewal, HLS playlists saved as one file, and the system's
  "came from the internet" marker. HTTP/3 is available as a build option.
- **Sync** in two-way, mirror and update modes, with preview, deletion guard, versions folder,
  schedules and runs on folder changes.
- **Browser extension** for Chrome, Edge and Firefox.
- **Share links** that expire, for S3-compatible storage and Storj (gateway or access grant).
- **Bookmarks** for folders on any remote or on this computer, on the Files and Remotes pages.
  One bookmark can open a folder on each side, and browse them together if that was on when it was
  saved.
- **Import** from rclone, FileZilla and FreeFileSync. FileZilla's bookmarks come with their local and
  server folders and "synchronized browsing". Importing from FileZilla again adds only what is missing.
- **Signed updates:** the app can download a newer version and keeps it only if its signature is
  right. It needs a build made with the maintainer's public key; `ls-release` makes the key and
  signs releases.
- **Package scripts** for Windows, Linux and macOS. `script\bundle-all.cmd` builds all Windows and Linux
  packages (`.zip`, installer, `.deb`, `.flatpak`, `.AppImage`, `.rpm`) with one command on Windows.
- **Documents:** README, user guide, build guide, status against the specification, and
  performance measurements.

### Changed

- The number of connections grows faster on servers that limit each connection.
- SFTP over long distances is about twice as fast on one connection.
- Moves on S3 need a third fewer requests.
- Names in a versions folder carry the time to the thousandth of a second.
- The details of a running transfer say why its method was chosen.
- The queue page shows every job instead of the newest 300.
- New names are checked against Windows' rules before anything is sent.
- Unusable entries in a hand-edited remotes file are named and set aside. The other entries keep
  working and nothing is dropped from the file.
- Each remote in the list on the Remotes page has a × in its corner to remove it without opening it.
- All saved passwords and keys are now kept in one keychain entry, read once per run. Entries saved
  by earlier builds move into it the first time they are used.
- `script/bundle-macos.sh` names the identity it signed with, which need not be a Developer ID.

### Fixed

- Copying or moving between two remotes on the same account that start in different folders put the files
  in the wrong place and reported success. Such a copy onto the same file, or a folder into itself, is now
  refused, and so is a sync between overlapping folders.
- On SFTP and FTP servers the app could not go above the folder the server starts in. Paths on them now
  always begin at the top of the server; the start folder is only where a remote opens.
- `script/bundle-macos.sh` stopped before signing and wrote nothing to `dist/`: a comment in the Info.plist
  template was taken for a placeholder left unfilled.
- The Flatpak could not be built in the release container: a tool it called is no longer in the runtime, and
  the app's icon was not recognised.
- FTP with implicit TLS could not transfer anything: the data connections were not announced as encrypted.
- On FTP servers that insist on TLS session reuse (the default of ProFTPD and vsftpd), transfers failed
  after a few uploads.
- On Pure-FTPd nothing could be uploaded, because its reply for a missing file was read as "already exists".
- On FTP servers without `MLSD`, names that start with a blank were listed without it.
- Starting an upload and reading a file back to verify it are now retried like the rest of a transfer.
- A sync in which one listing failed for a moment left that folder out and still reported success.
  Listings are now repeated, and a run with a folder that could not be read counts as incomplete
  (`lsync` exit code 1).
- A file that could not be looked at right after a two-way sync copied it was not remembered, so deleting it
  later could bring it back.
- A crash during a move could lead to the source being deleted although the destination was a
  different file of the same size.
- A resumed transfer whose partial file was gone could end with blank gaps in it. This now also
  covers files written in place.
- After one unsuccessful attempt to add a connection, a download could stay slow until it ended.
- Rolling back a move could leave the copy behind, or stop half-way after a second crash.
- A file that failed because it changed on the server could never be retried.
- "Keep both" in a sync could overwrite an earlier conflict copy.
- Captured browser downloads that the app could not fetch (form results, links that work once, files
  behind a login) were lost. The app now tries the link before it takes over.
- A sync checked its plan only once, before it started. A file edited while a long sync ran could be
  overwritten or deleted. Every file is now checked again when its turn comes.
- A sync that deleted a folder moved all of it to the recycle bin, including files that had appeared
  in it after the preview. Folders are now removed only when they are empty.
- Two versions of a file made within one second could replace each other in the versions folder.
- Rolling back a move could delete the only copy of a file if another file of the same size had
  taken its old name.
- Unknown jump hosts from `~/.ssh/config` were refused without asking.
- With `LSYNC_HOME` set, trusted SSH servers were still written to `~/.ssh/known_hosts`.
- Storj connections in automatic mode did not offer share links.
- A long error message pushed the Retry, Remove and details buttons of a failed job out of the window.
- In a small window, buttons of the Queue, Downloads, Sync and Remotes pages lay outside it.
- Syncing with S3 storage took the time of the upload for the time of the file. Files were skipped as
  "changed after the preview" or copied again on every run. Folders copied from S3 got the wrong
  times.
- SFTP servers with one-time codes asked for several codes at once. They now use one connection and
  one code.
- On macOS the keychain asked for permission again and again: once for each saved password or key, and
  again for each one when a remote was removed, even after "Always Allow". It now asks at most once per run,
  and removing a remote no longer asks.
- Removing a remote closed the editor even when it showed a different remote.
- Pressing End in a long queue did not scroll to the last job.
- Jobs added at the same moment could be drawn in the wrong order.
- Damaged or hostile video playlists could crash the download.

### Security

- Names such as `CON`, names ending in a dot or space, and paths containing `..` are refused,
  also when they come from job files or other programs.
- File names suggested by servers are limited in length.
- The link between the app and the command line limits the size of messages, and compares its
  secret in constant time.
