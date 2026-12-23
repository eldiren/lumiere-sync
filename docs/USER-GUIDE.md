# Lumiere Sync user guide

Lumiere Sync moves files between this computer and remote storage, downloads links over several
connections, and keeps folders in step. It has a desktop app (`lumiere-sync`) and a command-line
tool (`lsync`). Both use the same saved connections, settings and queue.

Lumiere Sync is open source (GPL-3.0) and free. There are no licence keys, trials, paid editions
or reminder screens, and every feature is available to everyone.

## Paths

A path is either local (`C:\Users\me\file.txt`, `./folder`) or `remote:path`, where `remote` is
the name of a saved connection: `nas:/backups/2026`, `bucket:photos/cat.jpg`. On Windows a single
letter before the colon is a drive, so `D:\data` is local.

## Saved connections (remotes)

```
lsync remote add nas sftp --host nas.example.org --user me
lsync remote add old ftp --host ftp.example.org --user me --security explicit-tls
lsync remote add bucket s3 --provider aws --region eu-west-1 --access-key AKIA... --bucket photos
lsync remote add vault storj --mode native --bucket archive
lsync remote list
lsync remote test nas
lsync remote remove nas
```

Passwords and keys are never typed as arguments. On a terminal `remote add` asks for them; in a
script, pipe them in:

```
lsync remote secret nas password < password.txt
```

They are kept in the system keychain (Windows Credential Manager, macOS Keychain, Secret Service
on Linux). For one run you can also set an environment variable named
`LSYNC_<REMOTE>_<FIELD>`, for example `LSYNC_NAS_PASSWORD`.

Storj works three ways: `native` (an access grant; encryption stays on this computer), `gateway`
(S3-compatible gateway; Storj's servers hold the key while they handle your data) and `automatic`
(uploads through the gateway, everything else native).

Plain FTP is not encrypted. The app says so whenever such a connection is saved or listed.

### Paths on a server

On SFTP and FTP remotes every path starts at the top of the server, with or without the slash:
`nas:/home/me/photos` and `nas:home/me/photos` are the same folder. This differs from `scp` and
`rclone`, where `nas:photos` is in your home folder.

In the app a remote opens in its start folder: the one the server puts you in, usually your home
folder, or the one set for the remote (`--root`). Up goes above it, as far as your account may see.
Typing `nas:` in the app opens the start folder and `nas:/` the top. In `lsync` commands `nas:` is
the top. A sync does not accept `nas:` alone on these remotes; say `nas:/` if you mean the top.

### Bookmarks

Bookmarks (favourites) lead to folders on any remote or on this computer.

- On the Files page, press the bookmark button beside the path, or Ctrl+D in the list. The same
  button takes the bookmark away.
- **Bookmark both sides…**, above the two lists, keeps the folders of both sides in one bookmark,
  for example a folder here and its place on a server. Opening it shows both again, and browses
  them together if that was on.
- Bookmarks are listed in the menu at the left of the path, below the remotes.
- The Remotes page lists them all, to open, rename or remove, and **Add bookmark…** takes a typed
  path.

They are kept in `bookmarks.toml`, next to the other settings. Removing a remote removes its
bookmarks, pairs with one side on it included.

### Importing from other programs

```
lsync import rclone                # reads rclone's own configuration file
lsync import filezilla             # reads FileZilla's site list
lsync import rclone path/to/rclone.conf
```

From FileZilla the bookmarks of each site come too, with their local and server folders and
"synchronized browsing". Bookmarks that belong to no site bring only their local folder. If you
imported your sites before, import again: sites that are saved already stay as they are and only
missing bookmarks are added.

The original file is only read. Saved passwords move to the keychain. Anything that could not be
carried over is listed under "Needs attention".

## Copying, moving, deleting

```
lsync cp -r ./photos nas:/backup/          # copy a folder into /backup
lsync cp report.pdf nas:/docs/final.pdf    # copy and name it
lsync mv bucket:old-name bucket:new-name   # rename, also on storage without real folders
lsync rm -r nas:/tmp/scratch
lsync ls -l nas:/backup
lsync stat nas:/backup/photos/cat.jpg
lsync mkdir nas:/new-folder
```

A destination ending in `/` (or one that is an existing folder) means "into this folder";
otherwise it is the new name.

When a file already exists, `lsync` asks what to do. To decide in advance:
`--overwrite`, `--update` (only replace older files), `--skip-existing` or `--rename` (keep both).

Other options: `--connections N` (1 to 32 per file), `--limit 20M` (bytes per second),
`--verify` (read the result back and compare it).

### Renaming on object storage

S3 and Storj have no folders to rename. `lsync mv` does the equivalent work for you: one
server-side move per object where the storage offers it, otherwise server-side copy, check, then
delete the old object, and as a last resort download and upload. Before a large move of this kind
it says how many objects and how much data are involved and asks. Such a move is not atomic:
if it is interrupted, some objects are at the old name and some at the new one. Nothing is lost;
`lsync resume` finishes it and `lsync resume <job> --roll-back` undoes it.

### Deleting

On local disks deleted files go to the recycle bin unless you pass `--permanent`. On remote
storage deletion is permanent, and `lsync` says so before it asks.

### Viewing and editing a file on a remote

In the app, select a file on a remote and choose **View / Edit** from the right-click menu, or
press F4. The file is copied to this computer and opens in the program your system uses for it.
The fetch is an ordinary job in the queue.

The copy is watched. When you save it, the app asks whether to upload it, and replaces the file
on the remote if you say yes. You can save and upload as often as you like. Tick **Finish
editing** to stop watching the file; after an upload the copy on this computer is then removed.

Before it asks, the app checks the file on the remote. If that file changed after you opened it,
the question says so, and uploading is no longer the default answer.

If you choose not to upload, the copy with your changes stays in the app's cache folder. Copies
that nobody touched for a week are removed when the app starts. Programs and scripts, and files
over 256 MiB, are asked about before they are opened.

## Downloads

```
lsync get https://example.org/big.iso
lsync get https://example.org/big.iso -o D:\Downloads\
lsync get https://example.org/file -H "X-Token: abc" --referer https://example.org/page
lsync get https://example.org/show/index.m3u8        # a video playlist, saved as one file
```

Large files are fetched over several connections when the server allows it. An interrupted
download continues where it stopped. Video playlists (HLS) are joined into a single file;
DRM-protected and live streams are refused. A stream download cannot continue part-way; if it is
interrupted it starts again.

Downloaded files carry the system's "came from the internet" marker, so the system warns before
running them.

For a password-protected link use `--user name`; the password comes from a prompt or from
`LSYNC_HTTP_PASSWORD`.

## The queue

Everything runs as a job in one queue, shared with the desktop app.

```
lsync queue                 # list jobs
lsync queue show 12         # one job, with any failed items
lsync queue pause 12
lsync queue cancel 12
lsync queue retry 12        # queue the failed items again
lsync queue clear           # forget finished jobs
lsync resume                # continue everything that was paused or interrupted
```

Pressing Ctrl+C pauses the running job. Finished files are kept and the rest continues with
`lsync resume`.

## Keeping folders in sync

```
lsync sync ./photos nas:/photos --mode mirror --dry-run   # show what would happen
lsync sync ./photos nas:/photos --mode mirror             # do it
lsync sync ./notes nas:/notes --mode two-way --save notes # save as a job
lsync sync notes                                          # run the saved job
lsync jobs                                                # list saved jobs
lsync import ffs backup.ffs_batch                         # take over a FreeFileSync job
```

Modes:

- `mirror`: the destination becomes a copy of the source. Extra files in the destination are
  deleted.
- `update`: new and changed files are copied to the destination. Nothing is ever deleted.
- `two-way`: changes on either side are carried to the other, including deletions. A file changed
  on both sides is a conflict and is left alone unless the job says otherwise.

A one-off sync must name its mode; there is no default that could delete files by surprise.

Safety checks stop a run, with exit code 4 and nothing changed, when it would delete more than
half of the files on a side (or more than 1000), or when a folder that held files before is now
empty or missing. Look at `--dry-run`, then pass `--yes` if the deletions are intended.

Other options: `--exclude "*.tmp"` (repeatable), `--compare size` or `--compare content`,
`--limit 20M`. Saved jobs live in the file shown by `lsync config path` under the name
`jobs.toml` and can hold more settings (filters, a versions folder for replaced and deleted
files, schedules).

While the desktop app is open it owns the queue; run syncs from the app, or close it first.

## Sharing

```
lsync share bucket:photos/cat.jpg --expires 7d
```

Prints a link that anyone can open until the stated time. Works with S3-compatible storage (up to 7
days) and Storj. The time shown is when the link really ends; Storj can shorten it on free accounts.

With a Storj access grant, making a link gives Storj's link service the key that decrypts the file's
folder. It may read only the shared file, and only until the link expires.

## Settings

```
lsync config list
lsync config get appearance
lsync config set appearance dark          # system (default), light or dark
lsync config set transfers.limit_down_bps 20M
lsync config path                         # where settings, remotes and the journal are kept
```

The app follows the system's light or dark mode unless you choose one. A change made here applies
to the running app immediately.

## Browser extension

The extension for Chrome, Edge and Firefox sends downloads to Lumiere Sync. The installers
connect it automatically. To do it by hand:

```
lsync extension register
lsync extension status
lsync extension unregister
```

## Scripts and automation

- `--json` prints one JSON document per line instead of text.
- `--yes` confirms destructive actions. Without a terminal, `lsync` never asks: a decision it
  cannot make stops the command instead.
- Exit codes: `0` success, `1` some items failed, `2` wrong usage, `3` could not connect or sign
  in, `4` stopped by a safety check.
